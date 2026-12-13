use crate::backend::{send_tracked, Backend, Command};
use crate::sending::Waiting;
use crate::ui::{self, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Enter on a plain-text draft: send it now, or queue it behind the one in flight.
pub fn enter(ui: &mut Ui, backend: &Backend, text: String) {
    if text.trim().is_empty() {
        if ui.input.sending.resume() {
            ui.status = "Sending held drafts in order".into();
        } else if ui.input.sending.held_elsewhere() {
            ui.status = "The held draft belongs to another Session; switch back to send it, \
                         or Alt+Delete discards it"
                .into();
        }
        return;
    }
    // Composer commands complete into their own draft, so they keep it in
    // place until the command settles; only prompts leave the composer.
    let prompt =
        !text.trim_start().starts_with('/') && crate::backend::commands::submits_prompt(&text);
    // Anything in flight or waiting goes first: new text never overtakes it,
    // or a refused earlier prompt could be resent after a later one.
    if ui.input.pending.is_some() || ui.input.sending.busy() {
        if !prompt {
            ui.status = "Wait for the current submission to run a command; draft kept".into();
            return;
        }
        match ui.input.sending.queue(text.clone()) {
            Ok(()) => {
                ui.input.replace_draft_if_unchanged(&text, "");
                ui.status = if ui.input.sending.held {
                    "Queued behind a held draft; Enter on an empty draft sends them in order"
                } else {
                    "Queued; sends after the current submission is confirmed"
                }
                .into();
            }
            Err(error) => ui.status = error.into(),
        }
        return;
    }
    match send_tracked(backend, Command::Submit(text.clone())) {
        Ok(id) if prompt => {
            ui.navigation
                .jumped(grapt_client::client::HistoryMove::Latest, id);
            ui.input.replace_draft_if_unchanged(&text, "");
            ui.input.sending.start(text.clone());
            ui.input.pending = Some(text);
            ui.status = "Submitting".into();
        }
        Ok(_) => {
            ui.input.pending = Some(text);
            ui.status = "Running command; draft kept until it completes".into();
        }
        Err(error) => ui.status = error.to_string(),
    }
}

/// Alt+Delete discards the held head entry; Alt+Up returns it to an empty
/// composer for editing. True when the key acted on the held queue.
pub fn key(key: KeyEvent, ui: &mut Ui) -> bool {
    if key.modifiers != KeyModifiers::ALT
        || !matches!(key.code, KeyCode::Up | KeyCode::Delete)
        || !ui.input.sending.held
    {
        return false;
    }
    if key.code == KeyCode::Up
        && ui.input.sending.held_elsewhere()
        && !ui.input.sending.held_unbound()
    {
        ui.status = "The held draft belongs to another Session; switch back to edit it".into();
        return true;
    }
    if key.code == KeyCode::Up && (!ui::draft(ui).is_empty() || ui.input.images.len() > 0) {
        ui.status = "Keep or clear the current draft before editing a held one".into();
        return true;
    }
    let Some(text) = ui.input.sending.take_held() else {
        return false;
    };
    if key.code == KeyCode::Up {
        ui.input.composer.insert_str(text);
        ui.input.recall.edited();
        ui.status = "Held draft returned to the composer; Enter sends it".into();
    } else {
        ui.status = match ui.input.sending.waiting_count() {
            0 => "Held draft discarded".into(),
            more => format!(
                "Held draft discarded; {more} more held · Enter on an empty draft sends them"
            ),
        };
    }
    true
}

/// A submission outcome reached the UI, delivered once. Accepted text leaves
/// recall's draft; refused text waits, held, at the head of the queue. It
/// never returns into the composer, where new typing would extend it into a
/// different message. `current` is false when the view has moved on, which
/// must still settle the outcome or Enter would wait on it forever. True when
/// the screen changed.
pub fn submission(
    ui: &mut Ui,
    (text, settlement, human): crate::backend::Submitted,
    current: bool,
) -> bool {
    ui.input.pending = None;
    // A refused checkpoint rewind never reopens anything to describe.
    if !settlement.is_accepted() {
        ui.session.edit().checkpoint_next = None;
    }
    let dirty = settlement.is_accepted()
        && human
        && if current {
            ui.input.submission_accepted(&text)
        } else {
            ui.input.replace_draft_if_unchanged(&text, "")
        };
    if let Some(refused) = ui.input.sending.settle(&text, &settlement) {
        ui.input.sending.requeue(refused);
    }
    dirty
}

/// Run a checkpoint chooser's rewind, as `enter` runs a typed command; its
/// draft stays in place until the command settles. False when not sent.
pub fn checkpoint(ui: &mut Ui, backend: &Backend, rewind: crate::checkpoints::Rewind) -> bool {
    let text = rewind.text.clone();
    match send_tracked(backend, Command::Checkpoint(rewind)) {
        Ok(_) => {
            ui.input.pending = Some(text);
            ui.status = "Running command; draft kept until it completes".into();
            true
        }
        Err(error) => {
            ui.status = error.to_string();
            false
        }
    }
}

/// Sends the next queued text once the previous submission is confirmed.
/// None is sent while a quit waits: it resumes only if the quit is refused.
pub fn advance(ui: &mut Ui, backend: &Backend) -> bool {
    if ui.input.pending.is_some() || !ui.launch.readiness.can_submit() || ui.quit.waiting() {
        return false;
    }
    let Some(text) = ui.input.sending.next() else {
        return false;
    };
    // Only prompts are queued, and each moves the view to the newest page.
    match send_tracked(backend, Command::Submit(text.clone())) {
        Ok(id) => {
            ui.navigation
                .jumped(grapt_client::client::HistoryMove::Latest, id);
            ui.input.sending.start(text.clone());
            ui.input.pending = Some(text);
            ui.status = "Submitting queued draft".into();
        }
        Err(error) => {
            let session = ui.input.sending.selected.clone();
            ui.input.sending.requeue(Waiting { session, text });
            ui.status = error.to_string();
        }
    }
    true
}
