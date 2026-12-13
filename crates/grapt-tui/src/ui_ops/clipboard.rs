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
        Content::Image(_, _) if ui.connect.visible() => {
            state.notice("Paste a text credential here", now);
        }
        Content::Image(image, draft) => match ui.input.images.add(image) {
            Ok(()) => {
                if let Some(draft) = draft {
                    ui.input.replace_draft_if_unchanged(&draft, "");
                }
                state.notice("Image attached; Up at start selects it", now);
            }
            Err(error) => state.notice(error, now),
        },
    });
    ui.clipboard = state;
    changed
}
