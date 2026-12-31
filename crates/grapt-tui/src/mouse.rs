// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// at bb64b894fd67158be0f874872e6d7bfe717e7368. Mouse capture/selection follows
// Apache-2.0, Copyright SpaceXAI).
//! Transcript drags copy painted text; Shift+drag retains native selection.
//! Modified by Grapt: agent selection also retains modal wheel ownership.
use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

mod draft;
mod scrollbar;

/// Advance whatever a held button repeats; whether anything moved.
pub(crate) fn tick(ui: &mut crate::ui::Ui, now: std::time::Duration) -> bool {
    let stepped = scrollbar::tick(ui, now);
    // A view that opened over the transcript takes the drag's screen away.
    if ui.selection.pressed() && ui.input_owned() {
        return ui.selection.clear() || stepped;
    }
    let area = ui.layout.transcript_area;
    let Some(rows) = ui.selection.step(area, &ui.transcript, now) else {
        return stepped;
    };
    ui.navigation.scroll(rows);
    true
}

/// How soon a held button next needs [`tick`], if one repeats anything.
pub(crate) fn ticking(ui: &crate::ui::Ui) -> Option<std::time::Duration> {
    if ui
        .selection
        .pulling(ui.layout.transcript_area, &ui.transcript)
    {
        Some(crate::selection::STEP)
    } else {
        scrollbar::ticking(ui).then_some(std::time::Duration::from_millis(100))
    }
}

/// Why a terminal mouse report was dropped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReportError {
    #[error("Mouse report is not UTF-8")]
    NotUtf8,
    #[error("Invalid mouse report")]
    Shape,
    #[error("Mouse report has extra fields")]
    ExtraFields,
    #[error("Invalid mouse report coordinates")]
    Coordinates,
    #[error("Mouse column is zero")]
    ZeroColumn,
    #[error("Mouse row is zero")]
    ZeroRow,
}

pub fn decode(bytes: &[u8]) -> Result<Option<Event>, ReportError> {
    let values = if bytes.starts_with(b"\x1b[M") && bytes.len() == 6 {
        [
            bytes[3].checked_sub(32).map(u16::from),
            bytes[4].checked_sub(32).map(u16::from),
            bytes[5].checked_sub(32).map(u16::from),
        ]
    } else {
        let text = std::str::from_utf8(bytes).map_err(|_| ReportError::NotUtf8)?;
        let body = text
            .strip_prefix("\x1b[<")
            .and_then(|s| s.strip_suffix(['M', 'm']))
            .ok_or(ReportError::Shape)?;
        let mut fields = body.split(';');
        let values = [
            fields.next().and_then(|s| s.parse().ok()),
            fields.next().and_then(|s| s.parse().ok()),
            fields.next().and_then(|s| s.parse().ok()),
        ];
        if fields.next().is_some() {
            return Err(ReportError::ExtraFields);
        }
        values
    };
    let [Some(button), Some(column), Some(row)] = values else {
        return Err(ReportError::Coordinates);
    };
    let column = column.checked_sub(1).ok_or(ReportError::ZeroColumn)?;
    let row = row.checked_sub(1).ok_or(ReportError::ZeroRow)?;
    let release = bytes.starts_with(b"\x1b[<") && bytes.ends_with(b"m");
    let kind = match (release, button & 0xe3) {
        (true, 0) | (false, 3) => MouseEventKind::Up(MouseButton::Left),
        (false, 0) => MouseEventKind::Down(MouseButton::Left),
        (false, 2) => MouseEventKind::Down(MouseButton::Right),
        (true, 2) => MouseEventKind::Up(MouseButton::Right),
        (false, 32) => MouseEventKind::Drag(MouseButton::Left),
        (false, 35) => MouseEventKind::Moved,
        (false, 64) => MouseEventKind::ScrollUp,
        (false, 65) => MouseEventKind::ScrollDown,
        _ => return Ok(None),
    };
    let mut modifiers = KeyModifiers::NONE;
    if button & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if button & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if button & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    Ok(Some(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })))
}

/// Returns whether the report changed anything worth painting.
pub fn handle(event: MouseEvent, ui: &mut crate::ui::Ui) -> bool {
    // The sign-in link opens on a click, Ctrl held or not: capturing the
    // mouse keeps the terminal from opening it.
    if ui.connect.visible()
        && ui.permissions.permission.is_none()
        && event.kind == MouseEventKind::Down(MouseButton::Left)
        && ui.connect.click(event.column, event.row)
    {
        return true;
    }
    if ui.question_shown() && !event.modifiers.contains(KeyModifiers::SHIFT) {
        return question(event, ui);
    }
    // Modal views and native Shift-selection own input before either pointer
    // region; an open picker's list takes its own wheel and scrollbar.
    let native = event.modifiers.contains(KeyModifiers::SHIFT);
    if ui.input_owned() || native {
        ui.cancel_mouse();
        let cleared = ui.selection.clear();
        let listed = !native && picker(event, ui);
        return listed || cleared || event.kind != MouseEventKind::Moved;
    }
    // A press in the draft keeps ownership until release.
    if ui.layout.composer_grab.is_some() && draft::handle(event, ui) {
        return true;
    }
    let point = Position::new(event.column, event.row);
    // A transcript grab keeps ownership across switcher rows until release.
    if ui.selection.pressed() {
        match event.kind {
            MouseEventKind::Drag(MouseButton::Left) => {
                ui.selection.drag(point);
                return true;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let (dragged, text) = if ui.selection.reaching() {
                    let area = ui.layout.transcript_area;
                    let transcript = &mut ui.transcript;
                    (true, ui.selection.finish_reach(point, area, transcript))
                } else {
                    ui.selection.release(point)
                };
                if let Some(text) = text {
                    if ui.preferences.values.copy_on_select {
                        ui.clipboard.request(crate::clipboard::Action::Copy(text));
                        ui.selection.mark_copied();
                    }
                } else if !dragged
                    && !ui.navigation.loading()
                    && !ui.input.mentions.visible()
                    && !ui.input.slash.visible()
                {
                    ui.transcript.click_tool(event.column, event.row);
                    crate::ui_ops::usage::open(ui);
                    crate::ui_ops::clipboard::copy_chosen(ui);
                }
                // Resolve against the painted disclosure before changing focus.
                ui.transcript.clear_tool_focus();
                return true;
            }
            _ => {}
        }
    }
    // The scrollbar owns its padding and ongoing grabs before text or agent rows.
    if scrollbar::handle(event, ui) {
        return true;
    }
    if event.kind == MouseEventKind::Moved {
        return false;
    }
    let rows = match event.kind {
        MouseEventKind::ScrollUp => i64::from(ui.preferences.values.wheel_rows),
        MouseEventKind::ScrollDown => -i64::from(ui.preferences.values.wheel_rows),
        MouseEventKind::Down(MouseButton::Right) => {
            ui.cancel_mouse();
            ui.selection.clear();
            if ui.mentions_enabled() {
                ui.launch.cancel();
                ui.clipboard.request(crate::clipboard::Action::Paste);
            }
            return true;
        }
        MouseEventKind::Down(MouseButton::Left) => {
            press(event, ui, point);
            return true;
        }
        _ => return true,
    };
    ui.selection.clear();
    ui.cancel_mouse();
    ui.launch.cancel();
    match &mut ui.workspace.edit().seat_view {
        Some(view) => view.scroll(rows),
        None => ui.navigation.scroll(rows),
    }
    true
}

/// The question card takes the pointer: a press on what it painted, and the
/// wheel to read a question taller than the screen.
fn question(event: MouseEvent, ui: &mut crate::ui::Ui) -> bool {
    ui.cancel_mouse();
    let cleared = ui.selection.clear();
    match event.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            ui.forms.click(Position::new(event.column, event.row));
        }
        MouseEventKind::ScrollUp => ui.forms.wheel(-1),
        MouseEventKind::ScrollDown => ui.forms.wheel(1),
        _ => return cleared,
    }
    true
}

/// A left press outside the scrollbar: an attachment, the draft, an agent
/// row, or the start of a transcript selection, in that order.
fn press(event: MouseEvent, ui: &mut crate::ui::Ui, point: Position) {
    ui.selection.clear();
    let popup = ui.input.mentions.visible() || ui.input.slash.visible();
    // An open popup is painted over the row.
    if !popup && ui.forms.row_at(point) {
        ui.launch.cancel();
        ui.forms.open();
        return;
    }
    if ui.mentions_enabled() && ui.input.images.click(event.column, event.row) {
        return;
    }
    if ui.mentions_enabled() && !popup && draft::handle(event, ui) {
        ui.launch.cancel();
        return;
    }
    if ui.layout.scrollbar_grab.is_none()
        && ui
            .switcher
            .click(&ui.session.agents, event.column, event.row)
    {
        ui.launch.cancel();
        return;
    }
    if ui.layout.scrollbar_grab.is_none()
        && ui.layout.transcript_area.contains(point)
        && !ui.navigation.loading()
        && !popup
    {
        ui.launch.cancel();
        // One selection at a time: Ctrl+C copies whichever is shown.
        let ratatui_textarea::DataCursor(row, column) = ui.input.composer.cursor();
        ui.input.composer.point((row, column), false);
        ui.selection.start(point);
        return;
    }
    ui.transcript.clear_tool_focus();
}

/// A pointer on the open picker's list, when the picker owns input; whether
/// it moved the list. Nothing here reaches the transcript behind it.
fn picker(event: MouseEvent, ui: &mut crate::ui::Ui) -> bool {
    if ui.connect.visible()
        || ui.permissions.permission.is_some()
        || ui.forms.focused
        || ui.input.recall.searching()
    {
        return false;
    }
    let wheel = usize::from(ui.preferences.values.wheel_rows);
    match &mut ui.modal {
        Some(crate::ui::ActiveModal::Models(picker)) => picker.pointer(event, wheel),
        Some(crate::ui::ActiveModal::Agents(picker)) => picker.pointer(event, wheel),
        Some(
            crate::ui::ActiveModal::Palette(_)
            | crate::ui::ActiveModal::Shortcuts(_)
            | crate::ui::ActiveModal::Settings(_)
            | crate::ui::ActiveModal::Grants(_)
            | crate::ui::ActiveModal::Usage(_)
            | crate::ui::ActiveModal::Crew(_)
            | crate::ui::ActiveModal::Command { .. }
            | crate::ui::ActiveModal::Checkpoints(_)
            | crate::ui::ActiveModal::Sessions(_)
            | crate::ui::ActiveModal::Projects(_),
        )
        | None => false,
    }
}

#[cfg(windows)]
pub fn native(
    flags: crossterm_winapi::EventFlags,
    buttons: crossterm_winapi::ButtonState,
    position: crossterm_winapi::Coord,
    modifiers: KeyModifiers,
) -> Option<Event> {
    use crossterm_winapi::EventFlags;
    let kind = match flags {
        EventFlags::MouseWheeled if buttons.scroll_up() => MouseEventKind::ScrollUp,
        EventFlags::MouseWheeled => MouseEventKind::ScrollDown,
        EventFlags::MouseMoved if buttons.left_button() => MouseEventKind::Drag(MouseButton::Left),
        EventFlags::MouseMoved => MouseEventKind::Moved,
        EventFlags::PressOrRelease | EventFlags::DoubleClick if buttons.left_button() => {
            MouseEventKind::Down(MouseButton::Left)
        }
        EventFlags::PressOrRelease | EventFlags::DoubleClick if buttons.right_button() => {
            MouseEventKind::Down(MouseButton::Right)
        }
        EventFlags::PressOrRelease if buttons.release_button() => {
            MouseEventKind::Up(MouseButton::Left)
        }
        _ => return None,
    };
    Some(Event::Mouse(MouseEvent {
        kind,
        column: position.x.max(0) as u16,
        row: position.y.max(0) as u16,
        modifiers,
    }))
}

#[cfg(test)]
mod scrollbar_tests;
#[cfg(test)]
mod tests;
