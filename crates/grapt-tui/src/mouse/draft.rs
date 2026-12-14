//! Pointer selection inside the draft. A press places the cursor before the
//! cell it lands on; a drag selects every cell from the pressed one to the
//! one under the pointer, both included; release copies the selection when
//! the user copies on select. Only draft text is ever selected: the prompt
//! gutter, rules, placeholder and hints are painting, not text.
use super::{MouseButton, MouseEvent, MouseEventKind, Position};
use crate::ui::Ui;

/// Whether the event belonged to a press in the draft.
pub(super) fn handle(event: MouseEvent, ui: &mut Ui) -> bool {
    match (event.kind, ui.layout.composer_grab) {
        (MouseEventKind::Down(MouseButton::Left), _) => {
            if !ui
                .layout
                .composer_text
                .contains(Position::new(event.column, event.row))
            {
                return false;
            }
            let Some(cell) = cell(event, ui) else {
                return false;
            };
            ui.layout.composer_grab = Some(cell);
            ui.input.composer.point(cell[0], false);
            true
        }
        (MouseEventKind::Drag(MouseButton::Left), Some(pressed)) => {
            select(event, ui, pressed);
            true
        }
        (MouseEventKind::Up(MouseButton::Left), Some(pressed)) => {
            ui.layout.composer_grab = None;
            if ui.input.composer.is_selecting() {
                select(event, ui, pressed);
            }
            if ui.preferences.values.copy_on_select {
                if let Some(text) = crate::forms::editor::selected_text(&ui.input.composer) {
                    ui.input.composer.mark_selection_copied();
                    crate::ui_ops::clipboard::copy_draft(ui, text);
                }
            }
            true
        }
        _ => false,
    }
}

/// Select from the pressed cell through the one under the pointer.
fn select(event: MouseEvent, ui: &mut Ui, [before, after]: [(usize, usize); 2]) {
    let Some([start, end]) = cell(event, ui) else {
        return;
    };
    let (anchor, cursor) = if start >= before {
        (before, end)
    } else {
        (after, start)
    };
    ui.input.composer.point(anchor, false);
    ui.input.composer.point(cursor, anchor != cursor);
}

/// The draft positions before and after the painted cell under the pointer,
/// clamped to the painted rows.
fn cell(event: MouseEvent, ui: &Ui) -> Option<[(usize, usize); 2]> {
    let area = ui.layout.composer_text;
    if area.is_empty() {
        return None;
    }
    let row = ui.layout.composer_top.saturating_add(usize::from(
        event.row.clamp(area.y, area.bottom() - 1) - area.y,
    ));
    let column = event.column.clamp(area.x, area.right()) - area.x;
    let at = |column| crate::forms::editor::position(&ui.input.composer, area.width, row, column);
    Some([at(column), at(column.saturating_add(1))])
}
