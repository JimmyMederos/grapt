//! A reply's own request details, opened from its footer's cached share.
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
