//! A reply's own request details, opened from its footer's cached share.
use crate::ui::{ActiveModal, Ui};

/// Show the details of the reply the transcript just had chosen, if any.
/// They are that reply's as recorded, pinned to its message, never those of
/// a later request.
pub fn open(ui: &mut Ui) {
    let Some(footer) = ui.transcript.take_opened_reply() else {
        return;
    };
    ui.modal = Some(ActiveModal::Command {
        pane: crate::command_pane::Pane::new(crate::transcript::turn_footer::details(&footer)),
        mcp: None,
    });
}
