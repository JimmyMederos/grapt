use crate::backend::{send_tracked, Backend, Command};
use crate::followups::State;
use crate::images::Settlement;
use crate::ui::{self, Ui};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub fn key(key: KeyEvent, ui: &mut Ui) -> bool {
    if key.code == KeyCode::Tab && key.modifiers.is_empty() {
        if !ui.running() {
            return false;
        }
        let text = match ui.outgoing_draft() {
            Ok(text) => text,
            Err(error) => {
                ui.status = error.into();
                return true;
            }
        };
        if !ui.prompt_ready || ui.pending.is_some() || ui.views.loading() {
            ui.status = "Wait for the current submission; draft kept".into();
        } else if text.trim_start().starts_with('/') {
            ui.status = "Enter runs slash commands; Tab queues a plain prompt".into();
        } else if !text.is_empty() && !crate::transcript::prompt::valid_prompt(&text) {
            ui.status =
                "Prompt is empty, too large or contains unsupported controls; draft kept".into();
        } else if !text.trim().is_empty() || ui.images.len() > 0 {
            match ui.images.submission(text.clone()) {
                Ok(prompt) => match ui.followups.enqueue(text.clone(), prompt.files) {
                    Ok(()) => {
                        ui.images.settle_local(Settlement::Accepted);
                        ui.replace_draft_if_unchanged(&text, "");
                        ui.status = "Follow-up queued; current work continues".into();
                    }
                    Err(error) => {
                        ui.images.settle_local(Settlement::Rejected);
                        ui.status = error.into();
                    }
                },
                Err(error) => ui.status = error.into(),
            }
        }
        return true;
    }
    if key.modifiers != KeyModifiers::ALT || !matches!(key.code, KeyCode::Up | KeyCode::Delete) {
        return false;
    }
    let Some(draft) = ui.followups.latest() else {
        return false;
    };
    if matches!(draft.state, State::Sending | State::Unconfirmed) {
        ui.status = "Submission started; use Alt+R to resolve an unconfirmed follow-up".into();
        return true;
    }
    let (draft_key, request) = (draft.key, draft.request.clone());
    if key.code == KeyCode::Up {
        if !ui::draft(ui).is_empty() || ui.images.len() > 0 || ui.pending.is_some() {
            ui.status = "Keep or clear the current draft before editing a queued follow-up".into();
            return true;
        }
        if let Err(error) = ui.images.restore(request.files) {
            ui.status = error.into();
            return true;
        }
        ui.composer.insert_str(request.text);
        ui.recall.edited();
        ui.status = "Follow-up returned to the draft; Tab queues it again".into();
    } else {
        ui.status = "Queued follow-up cancelled".into();
    }
    ui.followups.remove(draft_key);
    true
}

pub fn advance(ui: &mut Ui, backend: &Backend) -> bool {
    if !ui.prompt_ready || ui.pending.is_some() || ui.views.loading() || ui.quit.waiting() {
        return false;
    }
    let Some((key, request)) = ui.followups.next() else {
        return false;
    };
    match send_tracked(backend, Command::Followup(request)) {
        Ok(id) => ui.followups.sent(key, id),
        Err(error) => {
            ui.followups.refuse(key);
            ui.status = error.to_string();
        }
    }
    true
}
