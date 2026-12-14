//! The usage hub's operations: a reply's own request details, opened from
//! its footer's cached share, and the history read each opening asks for.
use crate::ui::{ActiveModal, Ui};

/// Open F4's Cache tab on the reply the transcript just had chosen, if any:
/// that reply's own request as recorded, pinned to its message, never a
/// later request's.
pub fn open(ui: &mut Ui) {
    let Some(footer) = ui.transcript.take_opened_reply() else {
        return;
    };
    ui.modal = Some(ActiveModal::Usage(crate::usage::Pane::reply(
        footer.message.clone(),
    )));
}

/// Ask once for the recorded usage each time the hub opens, and forget the
/// answer's standing once it closes, so the next opening reads afresh. True
/// when what the hub shows changed.
pub(crate) fn request_history(ui: &mut Ui, backend: &crate::backend::Backend) -> bool {
    let open = matches!(ui.modal, Some(ActiveModal::Usage(_)));
    ui.usage.update(|usage| {
        usage.follow_hub(open, || {
            crate::backend::send(backend, crate::backend::Command::UsageDays)
        })
    })
}
