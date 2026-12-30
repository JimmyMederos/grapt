//! Composer editing, overlay, vim, and draft-submission key routing.
use super::{draft, history_request};
use crate::{
    backend::{Backend, Command, SendError},
    send,
    ui::Ui,
    MAX_DRAFT,
};
use crossterm::event::{self, KeyCode, KeyModifiers};

/// Vim mode's turn at a draft key: `None` when Vim is not reading keys,
/// otherwise whether it consumed this one. Suggestion lists must already be
/// synced to the draft.
fn vim_key(key: event::KeyEvent, ui: &mut Ui) -> Option<bool> {
    // Recall search owns typing; an open suggestion list owns Esc in Insert.
    let suggesting = ui.input.suggesting();
    if ui.preferences.values.input_mode != crate::settings::InputMode::Vim
        || ui.input.recall.searching()
        || (ui.input.vim.mode() == crate::vim::Mode::Insert && suggesting)
    {
        return None;
    }
    let room = MAX_DRAFT.saturating_sub(ui.input.pastes.expanded_len(&draft(ui)));
    match ui.input.vim.key(key, &mut ui.input.composer, room) {
        crate::vim::Outcome::Handled { edited } => {
            if edited {
                ui.input.recall.edited();
            }
            Some(true)
        }
        crate::vim::Outcome::TooLarge => {
            ui.status = "Draft is at its size limit; nothing was added".into();
            Some(true)
        }
        crate::vim::Outcome::Pass => Some(false),
    }
}

pub(super) fn composer_overlay_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
) -> Option<Result<bool, SendError>> {
    if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
        if ui.mentions_enabled() {
            ui.clipboard.request(crate::clipboard::Action::Paste);
        }
        return Some(Ok(false));
    }
    if key.code == KeyCode::F(8) {
        ui.transcript.toggle_details();
        return Some(Ok(false));
    }
    // A selection reaching the start is the draft's to delete, not a chip's.
    let at_start = ui.input.composer.cursor() == (0, 0) && !ui.input.composer.is_selecting();
    if ui.mentions_enabled() && ui.input.images.key(key, at_start) {
        return Some(Ok(false));
    }
    // Alt+arrows reach the agents first. Its Esc back to the main
    // view waits until Vim has had Insert and pending-operator Esc.
    let vim = ui.preferences.values.input_mode == crate::settings::InputMode::Vim;
    let switcher_first = !vim
        || (matches!(key.code, KeyCode::Down | KeyCode::Left | KeyCode::Right)
            && key.modifiers.contains(KeyModifiers::ALT));
    if switcher_first && crate::ui_ops::crew::agent_key(key, ui, backend) {
        return Some(Ok(false));
    }
    if key.code == KeyCode::Char('o')
        && key.modifiers == KeyModifiers::CONTROL
        && ui.launch.readiness.can_submit()
        && !ui.input.picking()
        && !ui.transcript.tools_focused()
    {
        if let Some(preview) = ui.input.pastes.preview_lines(&draft(ui)) {
            ui.modal = Some(crate::ui::ActiveModal::Command {
                pane: crate::command_pane::Pane::new(preview),
                mcp: None,
            });
            return Some(Ok(false));
        }
    }
    if !ui.input.picking() && ui.transcript.tool_key(key) {
        crate::ui_ops::usage::open(ui);
        crate::ui_ops::clipboard::copy_chosen(ui);
        return Some(Ok(false));
    }
    if ui.mentions_enabled() {
        ui.input.mentions.sync(&ui.input.composer, true);
    }
    let enabled = ui.input.pending.is_none()
        && ui.launch.readiness.attached()
        && !ui.input.recall.searching();
    ui.input.sync_slash(enabled);
    // Focused attachments, switcher and disclosures answered above; Vim
    // reads the suggestion lists as this draft now shows them.
    if let Some(consumed) = vim_key(key, ui) {
        if consumed || (!switcher_first && crate::ui_ops::crew::agent_key(key, ui, backend)) {
            return Some(Ok(false));
        }
        // Normal mode's Esc interrupts running work or closes suggestions,
        // but never opens the session picker on a habitual press.
        if key.code == KeyCode::Esc && !ui.session.stoppable() && !ui.input.suggesting() {
            return Some(Ok(false));
        }
    }
    if ui.mentions_enabled() {
        match ui.input.mentions.key(key, &mut ui.input.composer) {
            Ok(true) => {
                ui.input.recall.edited();
                return Some(Ok(false));
            }
            Err(error) => {
                ui.status = error.to_string();
                return Some(Ok(false));
            }
            Ok(false) => {}
        }
    }
    if let Some(suffix) = ui.input.slash.key(key) {
        if !suffix.is_empty() {
            ui.input.insert(&suffix);
        }
        return Some(Ok(false));
    }
    let input = &mut ui.input;
    if input.recall.key(key, &ui.transcript, &mut input.composer) {
        return Some(Ok(false));
    }
    if key.code == KeyCode::Char('?')
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && draft(ui).is_empty()
        && ui.input.images.len() == 0
    {
        return Some(crate::actions::run(
            crate::actions::Action::Help,
            ui,
            backend,
        ));
    }
    if crate::ui_ops::sending::key(key, ui) || crate::ui_ops::followups::key(key, ui) {
        return Some(Ok(false));
    }
    None
}

pub(super) fn edit_or_navigate(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
) -> Result<bool, SendError> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('r')
            if key.modifiers == KeyModifiers::ALT && ui.launch.readiness.attached() =>
        {
            if ui.input.pending.is_none() {
                let text = match ui.input.outgoing_draft() {
                    Ok(text) => text,
                    Err(error) => {
                        ui.status = error.into();
                        return Ok(false);
                    }
                };
                match send(backend, Command::Retry(text.clone())) {
                    Ok(()) => {
                        ui.input.pending = Some(text);
                        ui.status = "Checking original submission; edit kept".into();
                    }
                    Err(error) => ui.status = error.to_string(),
                }
            }
        }
        KeyCode::Home if control => {
            let movement = grapt_client::client::HistoryMove::Beginning;
            ui.navigation.jump(movement);
            history_request(ui, backend, movement);
        }
        KeyCode::End if control => {
            let movement = grapt_client::client::HistoryMove::Latest;
            ui.navigation.jump(movement);
            history_request(ui, backend, movement);
        }
        KeyCode::End
            if key.modifiers.is_empty()
                && (ui.session.history.browsing || ui.transcript.away_from_tail()) =>
        {
            let movement = grapt_client::client::HistoryMove::Latest;
            ui.navigation.jump(movement);
            history_request(ui, backend, movement);
        }
        KeyCode::PageUp | KeyCode::PageDown => {
            let rows = if key.code == KeyCode::PageUp { 20 } else { -20 };
            match &mut ui.workspace.edit().seat_view {
                Some(view) => view.scroll(rows),
                None => ui.navigation.scroll(rows),
            }
        }
        KeyCode::Esc if ui.views.loading() => {}
        // Precedence: `Transcript::tool_key` (in `composer_overlay_key`) claims
        // `BackTab` first whenever any focusable tool summary or diff is painted
        // in the viewport (and no overlay is active), keeping keyboard-only tool
        // disclosure reachable in every state. When none are painted, `Shift+Tab`
        // cycles known safe presets without ever widening an unknown policy.
        KeyCode::BackTab if ui.input.pending.is_none() && ui.launch.readiness.can_submit() => {
            cycle_permission_mode(ui, backend);
        }
        KeyCode::Esc if ui.session.stoppable() => {
            let server_queued = ui.session.queued.total + ui.session.queued.steering_total > 0;
            let local_steered = ui.input.followups.steer_on_interrupt();
            if let Err(error) = send(
                backend,
                Command::InterruptAndResume(ui.session.live_execution.clone()),
            ) {
                ui.status = error.to_string();
            } else if server_queued || local_steered {
                ui.status = "Stopping current turn to steer to queued message…".into();
            }
        }
        KeyCode::Esc => {
            ui.modal = Some(crate::ui::ActiveModal::Sessions(
                crate::sessions::Picker::new(&ui.session.agents),
            ))
        }
        KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
            return send_or_run_draft(ui, backend);
        }
        KeyCode::Backspace
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            if !crate::paste_fold::backspace_chip(&mut ui.input.composer) {
                ui.input.composer.input(key);
            }
            ui.input.pastes.prune(&draft(ui));
            ui.input.recall.edited();
        }
        _ => {
            let added = match key.code {
                KeyCode::Char(ch) => ch.len_utf8(),
                KeyCode::Enter => 1,
                _ => 0,
            };
            let current = draft(ui);
            if ui.input.pastes.expanded_len(&current).saturating_add(added) <= MAX_DRAFT {
                ui.input.composer.input(key);
                ui.input.pastes.prune(&draft(ui));
                ui.input.recall.edited();
            }
        }
    }
    Ok(false)
}

fn cycle_permission_mode(ui: &mut Ui, backend: &Backend) {
    let next = match ui.permissions.mode_label().as_deref() {
        Some("inspect") => Some("author"),
        Some("author") => Some("maintainer"),
        Some("maintainer") => Some("inspect"),
        Some("bypass") => Some("maintainer"),
        _ => None,
    };
    match next {
        Some(next) => match send(backend, Command::Submit(format!("/permissions {next}"))) {
            Ok(()) => ui.status = format!("Switching permission mode to {next}…"),
            Err(error) => ui.status = error.to_string(),
        },
        None => {
            ui.status = "Permission mode unavailable; open /permissions to inspect.".into();
        }
    }
}

fn send_or_run_draft(ui: &mut Ui, backend: &Backend) -> Result<bool, SendError> {
    let text = match ui.input.outgoing_draft() {
        Ok(text) => text,
        Err(error) => {
            ui.status = error.into();
            return Ok(false);
        }
    };
    if crate::ui_ops::seat_view::refuse_command(ui, &text) {
        return Ok(false);
    }
    if let Some(action) = crate::actions::slash(&text) {
        if let Some(reason) = ui.action_unavailable(action) {
            ui.status = reason.into();
            return Ok(false);
        }
        let exit = match crate::actions::run(action, ui, backend) {
            Ok(exit) => exit,
            Err(error) => {
                ui.status = error.to_string();
                return Ok(false);
            }
        };
        ui.input.composer.replace("");
        ui.input.vim.settle(&mut ui.input.composer);
        ui.input.recall.edited();
        return Ok(exit);
    }
    if let Some(path) = text
        .trim()
        .strip_prefix("/attach ")
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let path = path
            .strip_prefix('"')
            .and_then(|p| p.strip_suffix('"'))
            .unwrap_or(path);
        ui.clipboard.request(crate::clipboard::Action::Attach {
            path: path.into(),
            draft: Some(text),
        });
        return Ok(false);
    }
    if text.trim() == "/attach" {
        ui.status = "Usage: /attach <image path>".into();
        return Ok(false);
    }
    if ui.workspace.seat_view.is_some() {
        // A viewed seat takes the message; the local session is untouched.
        if ui.input.images.len() > 0 {
            ui.status = "Images cannot be sent to a StateEngine seat; draft kept".into();
        } else {
            crate::ui_ops::seat_view::submit(ui, backend, &text);
        }
    } else if !ui.launch.readiness.can_submit() {
        ui.status = if ui.launch.readiness == crate::launch::Readiness::Paused {
            "Startup paused. Ctrl+O retry reads; draft kept".into()
        } else if ui.launch.readiness == crate::launch::Readiness::Unresolved {
            "Repository unresolved. Ctrl+O retry reads; draft kept".into()
        } else {
            "Restoring saved choices; draft kept".into()
        };
    } else if ui.session.model.is_none()
        && ui.connect.zero_connections()
        && (!text.trim().is_empty() || ui.input.images.len() > 0)
        && crate::backend::commands::submits_prompt(&text)
    {
        ui.status =
            "No provider connected; run /connect or press Ctrl+A to add one. Draft kept.".into();
    } else if ui.input.images.len() == 0 {
        crate::ui_ops::sending::enter(ui, backend, text);
    } else if ui.input.pending.is_some() || ui.input.sending.busy() {
        // Images stay with their draft until earlier submissions settle.
        ui.status = "Wait for the current submission to send images; draft kept".into();
    } else {
        let command = match ui.input.images.submission(text.clone()) {
            Ok(prompt) => Command::SubmitImages(prompt),
            Err(error) => {
                ui.status = error.into();
                return Ok(false);
            }
        };
        match crate::backend::send_tracked(backend, command) {
            Ok(id) => {
                ui.input.images.sent(id);
                if crate::backend::commands::submits_prompt(&text) {
                    ui.navigation
                        .jumped(grapt_client::client::HistoryMove::Latest, id);
                }
                ui.status = "Submitting; draft kept until confirmed".into();
                ui.input.pending = Some(text);
            }
            Err(error) => ui.status = error.to_string(),
        }
    }
    Ok(false)
}
