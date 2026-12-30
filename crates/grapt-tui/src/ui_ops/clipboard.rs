use crate::clipboard::{Content, Worker};
use crate::ui::Ui;
use std::time::Duration;

pub fn poll(worker: &mut Worker, ui: &mut Ui, now: Duration) -> bool {
    let can_paste = (ui.mentions_enabled()
        || (ui.connect.accepts_input() && ui.permissions.permission.is_none()))
        && !ui.quit.waiting();
    // Temporarily move clipboard state out so the worker owns its fields while
    // `apply` still has full `&mut Ui` access for paste/image routing.
    let mut state = std::mem::take(&mut ui.clipboard);
    let changed = worker.poll_with(&mut state, can_paste, now, |state, content| match content {
        Content::Text(text) => {
            crate::ui_ops::paste::paste(&text, ui);
            if let Some(action) = ui.clipboard.take_request() {
                state.request(action);
            }
        }
        Content::Literal(text) => {
            if ui.connect.visible() {
                ui.connect.paste(&text);
            } else {
                crate::ui_ops::paste::insert_paste(&text, ui);
            }
        }
        // The worker's owner keeps this one: it is no paste.
        Content::Terminal(_) => {}
        Content::Image(_, _) if ui.connect.visible() => {
            state.notice("Paste a text credential here", now);
        }
        Content::Image(image, draft) => match ui.input.images.add(image) {
            Ok(()) => {
                if let Some(draft) = draft {
                    ui.input.replace_draft_if_unchanged(&draft, "");
                }
                state.notice("Image attached; Backspace at start removes it", now);
            }
            Err(error) => state.notice(error, now),
        },
    });
    ui.clipboard = state;
    changed
}

/// Copy the reply whose footer chip was just chosen, if one was.
pub(crate) fn copy_chosen(ui: &mut Ui) {
    if let Some(reply) = ui.transcript.take_copied_reply() {
        ui.clipboard
            .request(crate::clipboard::Action::CopyReply(reply));
    }
}

/// What Ctrl+C did with a selection.
pub(crate) enum SelectionCopy {
    /// Nothing was selected.
    Absent,
    /// The selection was copied and ended.
    Copied,
    /// Copy-on-select had already copied it, so it was only ended.
    Dismissed,
}

/// Copy the draft's selection, else the transcript's, and end it. A
/// selection copy-on-select already copied is ended without a second copy.
pub(crate) fn copy_selection(ui: &mut Ui) -> SelectionCopy {
    if let Some(text) = crate::forms::editor::selected_text(&ui.input.composer) {
        let copied = ui.input.composer.selection_copied();
        let ratatui_textarea::DataCursor(row, column) = ui.input.composer.cursor();
        ui.input.composer.point((row, column), false);
        if copied {
            return SelectionCopy::Dismissed;
        }
        copy_draft(ui, text);
        return SelectionCopy::Copied;
    }
    let Some(text) = ui.selection.text() else {
        return SelectionCopy::Absent;
    };
    let copied = ui.selection.copied();
    ui.selection.clear();
    if copied {
        return SelectionCopy::Dismissed;
    }
    ui.clipboard.request(crate::clipboard::Action::Copy(text));
    SelectionCopy::Copied
}

/// Copy draft text as it would be sent: a whole folded paste copies its
/// content, and a partly selected one its visible label.
pub(crate) fn copy_draft(ui: &mut Ui, text: String) {
    let text = ui
        .input
        .pastes
        .expand_checked(&text)
        .unwrap_or_else(|_| crate::paste_fold::strip_sentinels(&text));
    ui.clipboard.request(crate::clipboard::Action::Copy(text));
}
