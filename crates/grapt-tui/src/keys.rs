//! Input routing keeps overlays separate from draft edits and service commands.
use crate::{
    backend::{Backend, Command, SendError},
    send,
    ui::Ui,
    MAX_DRAFT,
};
use crossterm::event::{self, KeyCode, KeyModifiers};

pub(super) fn edits_composer(key: event::KeyEvent) -> bool {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return false;
    }
    match key.code {
        KeyCode::Char(_)
        | KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Home
        | KeyCode::End => true,
        KeyCode::Enter => key.modifiers.contains(KeyModifiers::SHIFT),
        _ => false,
    }
}

pub(super) use crate::ui::draft;
pub(super) use crate::ui_ops::paste::paste;

#[cfg(test)]
pub(super) fn handle_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
) -> Result<bool, SendError> {
    handle_at(key, ui, backend, std::time::Duration::ZERO)
}

pub(super) fn handle_at(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<bool, SendError> {
    // Any deliberate key disarms automatic launch; cursor edits and navigation
    // keep ownership even when their text happens to remain unchanged.
    if !ui.connect.visible()
        && key.code == KeyCode::Char('o')
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(
            ui.launch.readiness,
            crate::launch::Readiness::Paused | crate::launch::Readiness::Unresolved
        )
    {
        match send(backend, Command::StartupRead) {
            Ok(()) => {
                ui.launch.readiness = crate::launch::Readiness::Connecting;
                ui.status = "Restoring saved Session choices…".into();
            }
            Err(error) => ui.status = error.to_string(),
        }
        return Ok(false);
    }
    ui.launch.cancel();
    // Scrolling a result is not acknowledgment of its paired safety notice.
    if !matches!(ui.modal, Some(crate::ui::ActiveModal::Command { .. })) {
        ui.command_notice = None;
    }
    if ui.permission.is_none() && ui.connect.visible() {
        if key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::CONTROL {
            if let Some(url) = ui.connect.url() {
                ui.clipboard.request(crate::clipboard::Action::Copy(url));
            }
        } else if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
            ui.clipboard.request(crate::clipboard::Action::Paste);
        } else {
            ui.clipboard.reset();
            ui.connect.key(key);
        }
        return Ok(false);
    }
    if crate::actions::key(key) == Some(crate::actions::Action::Connect) {
        return crate::actions::run(crate::actions::Action::Connect, ui, backend);
    }
    if let Some(ask) = ui.permission.clone() {
        permission_key(key, ui, backend, now, ask);
        return Ok(false);
    }
    let context = crate::ui_ops::keybindings::context(ui);
    if context == crate::keybindings::Context::Questions
        && key.code == KeyCode::F(6)
        && key.modifiers.is_empty()
    {
        return crate::actions::run(crate::actions::Action::Questions, ui, backend);
    }
    let action = match ui.chords.advance(key, &ui.bindings, context, now) {
        crate::keybindings::Match::Pass => None,
        crate::keybindings::Match::Consumed => return Ok(false),
        crate::keybindings::Match::Action(action) => Some(action),
    };
    if let Some(outcome) = modal_key(key, action, ui, backend, now)? {
        return Ok(outcome);
    }
    if let Some(action) = action {
        return Ok(crate::actions::activate(action, ui, backend));
    }
    if let Some(outcome) = composer_overlay_key(key, ui, backend) {
        return outcome;
    }
    edit_or_navigate(key, ui, backend)
}

fn permission_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
    ask: grapt_client::PermissionAsk,
) {
    match key.code {
        KeyCode::F(4) => {
            ui.permission_details = !ui.permission_details;
            ui.permission_scroll = 0;
            return;
        }
        KeyCode::Esc if ui.permission_details => {
            ui.permission_details = false;
            ui.permission_scroll = 0;
            return;
        }
        KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
            ui.permission_details = true;
        }
        _ => {}
    }
    match key.code {
        KeyCode::PageUp => {
            ui.permission_scroll = ui.permission_scroll.saturating_sub(ui.permission_page)
        }
        KeyCode::PageDown => {
            ui.permission_scroll = ui.permission_scroll.saturating_add(ui.permission_page)
        }
        KeyCode::Home => ui.permission_scroll = 0,
        KeyCode::End => ui.permission_scroll = usize::MAX,
        _ => {}
    }
    if !ui.permission_input.ready(now)
        || key.kind != event::KeyEventKind::Press
        || !key.modifiers.is_empty()
    {
        return;
    }
    let choice = match key.code {
        KeyCode::Char('y' | 'o') => Some(grapt_client::wire::PermissionReplyChoice::Once),
        KeyCode::Char('n' | 'r') => Some(grapt_client::wire::PermissionReplyChoice::Reject),
        KeyCode::Char('s') => Some(grapt_client::wire::PermissionReplyChoice::Session),
        KeyCode::Char('a') if ask.allow_always => {
            Some(grapt_client::wire::PermissionReplyChoice::Always)
        }
        _ => None,
    };
    if let Some(choice) = choice {
        ui.permission_scroll = 0;
        ui.status = match send(backend, Command::Reply(ask, choice)) {
            Ok(()) => "Sending permission reply…".into(),
            Err(error) => error.to_string(),
        };
    }
}

/// Routes a key to the open command palette; `Some` closes it with a choice.
pub(crate) fn palette_key(
    key: event::KeyEvent,
    action: Option<crate::actions::Action>,
    ui: &mut Ui,
) -> Option<crate::command_palette::Target> {
    use crate::{actions::Action, command_palette::Target, ui::ActiveModal};
    let open = ui
        .modal
        .take_if(|modal| matches!(modal, ActiveModal::Palette(_)));
    let Some(ActiveModal::Palette(mut picker)) = open else {
        return None;
    };
    if key.code == KeyCode::Esc || action == Some(Action::Palette) {
        return None;
    }
    if action == Some(Action::Help) {
        return Some(Target::Action(Action::Help));
    }
    let rows = ui.palette_entries(picker.query());
    let target = picker.key(key, &rows);
    if target.is_none() {
        ui.modal = Some(ActiveModal::Palette(picker));
    }
    target
}

/// Route a key to the open usage hub; `true` when it owned the key.
fn usage_key(key: event::KeyEvent, ui: &mut Ui) -> bool {
    let Some(crate::ui::ActiveModal::Usage(mut pane)) = ui
        .modal
        .take_if(|modal| matches!(modal, crate::ui::ActiveModal::Usage(_)))
    else {
        return false;
    };
    match pane.key(key) {
        crate::usage::Outcome::Close => return true,
        crate::usage::Outcome::Kept => {}
        crate::usage::Outcome::Config(key) => {
            crate::ui_ops::settings::edit(key, &mut pane.config, ui);
        }
    }
    ui.modal = Some(crate::ui::ActiveModal::Usage(pane));
    true
}

fn modal_key(
    key: event::KeyEvent,
    action: Option<crate::actions::Action>,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<Option<bool>, SendError> {
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Palette(_))) {
        ui.clipboard.reset();
        if let Some(target) = palette_key(key, action, ui) {
            match target {
                crate::command_palette::Target::Action(action) => {
                    return Ok(Some(crate::actions::activate(action, ui, backend)))
                }
                crate::command_palette::Target::Command(command) => {
                    crate::actions::dismiss_views(ui);
                    crate::actions::stage(&command, ui);
                }
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Shortcuts(pane)) = &mut ui.modal {
        if pane.key(key) {
            ui.modal = None;
        }
        return Ok(Some(false));
    }
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Settings(_))) {
        crate::ui_ops::settings::key(key, ui);
        return Ok(Some(false));
    }
    if !ui.forms.focused {
        if let Some(
            action @ (crate::actions::Action::Palette
            | crate::actions::Action::Help
            | crate::actions::Action::SessionSlot(_)),
        ) = action
        {
            return Ok(Some(crate::actions::activate(action, ui, backend)));
        }
    }
    if let Some(crate::ui::ActiveModal::Grants(pane)) = &mut ui.modal {
        if key.code == KeyCode::Esc {
            ui.modal = None;
        } else if let Some(action) = pane.key(key.code) {
            match action {
                crate::grants::Action::Revoke(request) => {
                    if let Err(error) = send(backend, Command::RevokeGrant(request)) {
                        pane.retry();
                        ui.status = error.to_string();
                    }
                }
                crate::grants::Action::SelectMode(args) => {
                    let cmd = format!("/permissions {args}");
                    match send(backend, Command::Submit(cmd)) {
                        Ok(()) => {
                            ui.modal = None;
                            ui.status = format!("Switching permission mode ({args})…");
                        }
                        Err(error) => {
                            pane.retry();
                            ui.status = error.to_string();
                        }
                    }
                }
            }
        }
        return Ok(Some(false));
    }
    if let Some(outcome) = crate::ui_ops::crew::key(key, ui, backend) {
        return Ok(Some(outcome));
    }
    if usage_key(key, ui) {
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Command { pane, .. }) = &mut ui.modal {
        if pane.key(key.code) {
            ui.modal = None;
        }
        return Ok(Some(false));
    }
    if let Some(outcome) = picker_key(key, ui, backend, now)? {
        return Ok(Some(outcome));
    }
    if action == Some(crate::actions::Action::Questions) {
        return crate::actions::run(crate::actions::Action::Questions, ui, backend).map(Some);
    }
    if ui.forms.focused {
        if let Some(request) = ui.forms.key(key) {
            if let Err(error) = send(backend, Command::Form(request)) {
                ui.forms.send_failed(error.to_string());
            }
        }
        return Ok(Some(false));
    }
    Ok(None)
}

/// Run a checkpoint's command as if typed: it completes into the composer,
/// so a rewind's reopened prompt lands there. A draft the user is writing
/// is never displaced, and nothing is touched while another submission or
/// the launch is still settling.
fn run_checkpoint(ui: &mut Ui, backend: &Backend, outcome: crate::checkpoints::Outcome) {
    let crate::checkpoints::Outcome::Run {
        command,
        shown,
        next,
    } = outcome
    else {
        return;
    };
    if !draft(ui).is_empty() || ui.images.len() > 0 {
        ui.status =
            "Keep or clear the current draft before returning to a checkpoint; nothing changed"
                .into();
        return;
    }
    if ui.pending.is_some()
        || ui.sending.busy()
        || !ui.launch.readiness.can_submit()
        || ui.quit.waiting()
    {
        ui.status =
            "Wait for the current submission before returning to a checkpoint; nothing changed"
                .into();
        return;
    }
    ui.composer.insert_str(&command);
    ui.recall.edited();
    match shown {
        Some(shown) => {
            let rewind = crate::checkpoints::Rewind {
                text: command,
                shown,
            };
            if crate::ui_ops::sending::checkpoint(ui, backend, rewind) {
                ui.checkpoint_next = next;
            }
        }
        None => crate::ui_ops::sending::enter(ui, backend, command),
    }
}

/// A chooser acts only on a plain key press: a release, a repeat, or a
/// chord with Ctrl, Alt or another modifier never confirms a choice.
fn plain_press(key: &event::KeyEvent) -> bool {
    key.kind == event::KeyEventKind::Press
        && (key.modifiers - event::KeyModifiers::SHIFT).is_empty()
}

fn picker_key(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
    now: std::time::Duration,
) -> Result<Option<bool>, SendError> {
    if let Some(crate::ui::ActiveModal::Checkpoints(picker)) = &mut ui.modal {
        if !plain_press(&key) {
            return Ok(Some(false));
        }
        match picker.key(key.code) {
            crate::checkpoints::Outcome::Stay => {}
            crate::checkpoints::Outcome::Close => ui.modal = None,
            outcome @ crate::checkpoints::Outcome::Run { .. } => {
                ui.modal = None;
                run_checkpoint(ui, backend, outcome);
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Agents(picker)) = &mut ui.modal {
        if !picker.pending {
            match key.code {
                KeyCode::Esc => ui.modal = None,
                KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                    picker.clear_filter();
                }
                KeyCode::Enter => {
                    if let Some(agent) = picker.selected().cloned() {
                        match send(backend, Command::ChooseAgent(agent)) {
                            Ok(()) => picker.pending = true,
                            Err(error) => ui.status = error.to_string(),
                        }
                    }
                }
                _ if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    picker.key(key.code);
                }
                _ => {}
            }
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Models(picker)) = &mut ui.modal {
        if picker.pending {
            return Ok(Some(false));
        }
        match key.code {
            KeyCode::Esc => ui.modal = None,
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => picker.clear_filter(),
            KeyCode::Enter => {
                if let Some(model) = picker.selected().cloned() {
                    if !model.enabled {
                        ui.status = "This model is disabled".into();
                    } else {
                        match send(backend, Command::Model(model)) {
                            Ok(()) => {
                                picker.pending = true;
                                ui.status = "Selecting model…".into();
                            }
                            Err(error) => ui.status = error.to_string(),
                        }
                    }
                }
            }
            _ if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                picker.key(key.code)
            }
            _ => {}
        }
        return Ok(Some(false));
    }
    if let Some(crate::ui::ActiveModal::Projects(picker)) = &mut ui.modal {
        match key.code {
            KeyCode::Esc => ui.modal = None,
            KeyCode::Enter => {
                let choice = picker.choose(&ui.stateengine);
                crate::ui_ops::projects::open(ui, backend, choice);
            }
            _ if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                picker.key(key.code, &ui.stateengine)
            }
            _ => {}
        }
        return Ok(Some(false));
    }
    if matches!(ui.modal, Some(crate::ui::ActiveModal::Sessions(_))) {
        return Ok(Some(crate::ui_ops::sessions::handle(key, ui, backend, now)));
    }
    Ok(None)
}

/// Vim mode's turn at a draft key: `None` when Vim is not reading keys,
/// otherwise whether it consumed this one. Suggestion lists must already be
/// synced to the draft.
fn vim_key(key: event::KeyEvent, ui: &mut Ui) -> Option<bool> {
    // Recall search owns typing; an open suggestion list owns Esc in Insert.
    let suggesting = ui.mentions.visible() || ui.slash.visible();
    if ui.preferences.values.input_mode != crate::settings::InputMode::Vim
        || ui.recall.searching()
        || (ui.vim.mode() == crate::vim::Mode::Insert && suggesting)
    {
        return None;
    }
    let room = MAX_DRAFT.saturating_sub(ui.pastes.expanded_len(&draft(ui)));
    match ui.vim.key(key, &mut ui.composer, room) {
        crate::vim::Outcome::Handled { edited } => {
            if edited {
                ui.recall.edited();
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

fn composer_overlay_key(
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
    if ui.mentions_enabled() && ui.images.key(key, ui.composer.cursor() == (0, 0)) {
        return Some(Ok(false));
    }
    // Alt+arrows reach the agents first. Its Esc back to the main
    // view waits until Vim has had Insert and pending-operator Esc.
    let vim = ui.preferences.values.input_mode == crate::settings::InputMode::Vim;
    let switcher_first = !vim
        || (matches!(key.code, KeyCode::Down | KeyCode::Left | KeyCode::Right)
            && key.modifiers.contains(KeyModifiers::ALT));
    if switcher_first && crate::ui_ops::subagents::key(key, ui, backend) {
        return Some(Ok(false));
    }
    if key.code == KeyCode::Char('o')
        && key.modifiers == KeyModifiers::CONTROL
        && ui.launch.readiness.can_submit()
        && !ui.recall.searching()
        && !ui.mentions.visible()
        && !ui.slash.visible()
        && !ui.transcript.tools_focused()
    {
        if let Some(preview) = ui.pastes.preview_lines(&draft(ui)) {
            ui.modal = Some(crate::ui::ActiveModal::Command {
                pane: crate::command_pane::Pane::new(preview),
                mcp: None,
            });
            return Some(Ok(false));
        }
    }
    if !ui.recall.searching()
        && !ui.mentions.visible()
        && !ui.slash.visible()
        && ui.transcript.tool_key(key)
    {
        crate::ui_ops::reply_details::open(ui);
        return Some(Ok(false));
    }
    if ui.mentions_enabled() {
        ui.mentions.sync(&ui.composer, true);
    }
    let enabled = ui.pending.is_none() && ui.launch.readiness.attached() && !ui.recall.searching();
    ui.slash.sync(&draft(ui), ui.composer.cursor(), enabled);
    // Focused attachments, switcher and disclosures answered above; Vim
    // reads the suggestion lists as this draft now shows them.
    if let Some(consumed) = vim_key(key, ui) {
        if consumed || (!switcher_first && crate::ui_ops::subagents::key(key, ui, backend)) {
            return Some(Ok(false));
        }
        // Normal mode's Esc interrupts a running turn or closes suggestions,
        // but never opens the session picker on a habitual press.
        let suggesting = ui.mentions.visible() || ui.slash.visible();
        if key.code == KeyCode::Esc && !ui.running() && !suggesting {
            return Some(Ok(false));
        }
    }
    if ui.mentions_enabled() {
        match ui.mentions.key(key, &mut ui.composer) {
            Ok(true) => {
                ui.recall.edited();
                return Some(Ok(false));
            }
            Err(error) => {
                ui.status = error.to_string();
                return Some(Ok(false));
            }
            Ok(false) => {}
        }
    }
    if let Some(suffix) = ui.slash.key(key) {
        if !suffix.is_empty() {
            ui.composer.insert_str(suffix);
            ui.recall.edited();
        }
        return Some(Ok(false));
    }
    if ui.recall.key(key, &ui.transcript, &mut ui.composer) {
        return Some(Ok(false));
    }
    if key.code == KeyCode::Char('?')
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && draft(ui).is_empty()
        && ui.images.len() == 0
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

fn edit_or_navigate(
    key: event::KeyEvent,
    ui: &mut Ui,
    backend: &Backend,
) -> Result<bool, SendError> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('r')
            if key.modifiers == KeyModifiers::ALT && ui.launch.readiness.attached() =>
        {
            if ui.pending.is_none() {
                let text = match ui.outgoing_draft() {
                    Ok(text) => text,
                    Err(error) => {
                        ui.status = error.into();
                        return Ok(false);
                    }
                };
                match send(backend, Command::Retry(text.clone())) {
                    Ok(()) => {
                        ui.pending = Some(text);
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
                && (ui.history.browsing || ui.transcript.away_from_tail()) =>
        {
            let movement = grapt_client::client::HistoryMove::Latest;
            ui.navigation.jump(movement);
            history_request(ui, backend, movement);
        }
        KeyCode::PageUp | KeyCode::PageDown => {
            let rows = if key.code == KeyCode::PageUp { 20 } else { -20 };
            match &mut ui.seat_view {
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
        KeyCode::BackTab if ui.pending.is_none() && ui.launch.readiness.can_submit() => {
            cycle_permission_mode(ui, backend);
        }
        KeyCode::Esc if ui.running() => {
            let server_queued = ui.queued.total + ui.queued.steering_total > 0;
            let local_steered = ui.followups.steer_on_interrupt();
            if let Err(error) = send(
                backend,
                Command::InterruptAndResume(ui.live_execution.clone()),
            ) {
                ui.status = error.to_string();
            } else if server_queued || local_steered {
                ui.status = "Stopping current turn to steer to queued message…".into();
            }
        }
        KeyCode::Esc => {
            ui.modal = Some(crate::ui::ActiveModal::Sessions(
                crate::sessions::Picker::new(&ui.agents),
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
            if !crate::paste_fold::backspace_chip(&mut ui.composer) {
                ui.composer.input(key);
            }
            ui.pastes.prune(&draft(ui));
            ui.recall.edited();
        }
        _ => {
            let added = match key.code {
                KeyCode::Char(ch) => ch.len_utf8(),
                KeyCode::Enter => 1,
                _ => 0,
            };
            let current = draft(ui);
            if ui.pastes.expanded_len(&current).saturating_add(added) <= MAX_DRAFT {
                ui.composer.input(key);
                ui.pastes.prune(&draft(ui));
                ui.recall.edited();
            }
        }
    }
    Ok(false)
}

fn cycle_permission_mode(ui: &mut Ui, backend: &Backend) {
    let next = match crate::chrome::permission_mode_label(ui).as_deref() {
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
    let text = match ui.outgoing_draft() {
        Ok(text) => text,
        Err(error) => {
            ui.status = error.into();
            return Ok(false);
        }
    };
    if crate::subagents::seat_view::refuse_command(ui, &text) {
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
        ui.composer.edit(|area| {
            area.clear();
        });
        ui.vim.settle(&mut ui.composer);
        ui.recall.edited();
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
        ui.status = "Reading image…".into();
        return Ok(false);
    }
    if text.trim() == "/attach" {
        ui.status = "Usage: /attach <image path>".into();
        return Ok(false);
    }
    if ui.seat_view.is_some() {
        // A viewed seat takes the message; the local session is untouched.
        if ui.images.len() > 0 {
            ui.status = "Images cannot be sent to a StateEngine seat; draft kept".into();
        } else {
            crate::subagents::seat_view::submit(ui, backend, &text);
        }
    } else if !ui.launch.readiness.can_submit() {
        ui.status = if ui.launch.readiness == crate::launch::Readiness::Paused {
            "Startup paused. Ctrl+O retry reads; draft kept".into()
        } else if ui.launch.readiness == crate::launch::Readiness::Unresolved {
            "Repository unresolved. Ctrl+O retry reads; draft kept".into()
        } else {
            "Restoring saved choices; draft kept".into()
        };
    } else if ui.images.len() == 0 {
        crate::ui_ops::sending::enter(ui, backend, text);
    } else if ui.pending.is_some() || ui.sending.busy() {
        // Images stay with their draft until earlier submissions settle.
        ui.status = "Wait for the current submission to send images; draft kept".into();
    } else {
        let command = match ui.images.submission(text.clone()) {
            Ok(prompt) => Command::SubmitImages(prompt),
            Err(error) => {
                ui.status = error.into();
                return Ok(false);
            }
        };
        match crate::backend::send_tracked(backend, command) {
            Ok(id) => {
                ui.images.sent(id);
                if crate::backend::commands::submits_prompt(&text) {
                    ui.navigation
                        .jumped(grapt_client::client::HistoryMove::Latest, id);
                }
                ui.status = "Submitting; draft kept until confirmed".into();
                ui.pending = Some(text);
            }
            Err(error) => ui.status = error.to_string(),
        }
    }
    Ok(false)
}

pub(super) fn history_request(
    ui: &mut Ui,
    backend: &Backend,
    movement: grapt_client::client::HistoryMove,
) {
    match crate::backend::send_tracked(backend, Command::Browse(movement)) {
        Ok(id) => ui.navigation.sent(id),
        Err(error) => {
            ui.navigation.failed();
            ui.status = error.to_string();
        }
    }
}
