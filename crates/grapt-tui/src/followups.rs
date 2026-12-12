//! Local follow-ups restore pending input.
// Copyright 2025 OpenAI. Modified for bounded Session ownership and explicit custody.
use crate::ids::CommandId;
use grapt_api::wire::PromptInputFileAttachmentDto;
use grapt_client::{
    wire::{MessageWireId, SessionWireId},
    Outcome,
};
use std::collections::VecDeque;

const MAX_QUEUED: usize = 16;
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Request {
    pub session: SessionWireId,
    pub text: String,
    pub files: Vec<PromptInputFileAttachmentDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Custody {
    Accepted,
    Unconfirmed,
    Refused,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Ready,
    Sending,
    Unconfirmed,
    Paused,
}

/// A queued draft's place in this window's queue, for the local operations an
/// unsent draft allows. It never travels with a command and converts to and
/// from nothing, so it cannot correlate a result: a sent draft is matched only
/// by the `CommandId` its send returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DraftKey(u64);

pub(crate) struct Draft {
    pub(crate) key: DraftKey,
    /// The command that carried this draft, once it was sent.
    sent: Option<CommandId>,
    pub(crate) request: Request,
    pub(crate) state: State,
    after: Option<MessageWireId>,
}

#[derive(Default)]
pub struct Queue {
    entries: VecDeque<Draft>,
    selected: Option<SessionWireId>,
    completion: Option<(MessageWireId, Outcome)>,
    active_after: Option<MessageWireId>,
    connected: bool,
    observed_running: Option<bool>,
    serial: u64,
    revision: u64,
    steer_on_interrupt: bool,
}

impl Queue {
    pub fn pending_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|draft| {
                Some(&draft.request.session) == self.selected.as_ref()
                    && matches!(draft.state, State::Ready | State::Paused)
            })
            .count()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn disconnected(&mut self) {
        self.connected = false;
        self.observed_running = None;
    }

    pub fn observe(
        &mut self,
        selected: Option<SessionWireId>,
        completion: Option<(MessageWireId, Outcome)>,
        connected: bool,
        observed_running: Option<bool>,
    ) {
        let same_session = self.selected == selected;
        if !same_session {
            self.pause();
        }
        if observed_running == Some(true) && (!same_session || self.observed_running != Some(true))
        {
            self.active_after = if same_session {
                self.completion.as_ref().map(|(id, _)| id.clone())
            } else {
                completion.as_ref().map(|(id, _)| id.clone())
            };
        }
        self.selected = selected;
        self.completion = completion;
        self.connected = connected;
        self.observed_running = observed_running;
        if connected && observed_running == Some(false) {
            if let Some((id, outcome)) = &self.completion {
                let keep_for_steer = self.steer_on_interrupt && *outcome == Outcome::Interrupted;
                for draft in &mut self.entries {
                    if Some(&draft.request.session) == self.selected.as_ref()
                        && draft.state == State::Ready
                        && draft.after.as_ref() != Some(id)
                        && *outcome != Outcome::Succeeded
                        && !keep_for_steer
                    {
                        draft.state = State::Paused;
                        self.revision = self.revision.wrapping_add(1);
                    }
                }
            }
        }
    }

    pub fn pause(&mut self) {
        self.steer_on_interrupt = false;
        for draft in &mut self.entries {
            if Some(&draft.request.session) == self.selected.as_ref() && draft.state == State::Ready
            {
                draft.state = State::Paused;
                self.revision = self.revision.wrapping_add(1);
            }
        }
    }

    /// Arm a ready local follow-up to dispatch immediately once an Esc interrupt
    /// settles; a second Esc while already armed pauses instead.
    pub fn steer_on_interrupt(&mut self) -> bool {
        let has_ready = self.entries.iter().any(|draft| {
            Some(&draft.request.session) == self.selected.as_ref() && draft.state == State::Ready
        });
        if has_ready && !self.steer_on_interrupt {
            self.steer_on_interrupt = true;
            true
        } else {
            self.pause();
            false
        }
    }

    pub(crate) fn enqueue(
        &mut self,
        text: String,
        files: Vec<PromptInputFileAttachmentDto>,
    ) -> Result<(), &'static str> {
        let session = self
            .selected
            .clone()
            .ok_or("No Session selected; draft kept")?;
        if self.observed_running != Some(true) {
            return Err("Tab queues a follow-up while work is running; Enter sends now");
        }
        if !self.connected {
            return Err("Connection unavailable; draft kept");
        }
        let size = |text: &str, files: &[PromptInputFileAttachmentDto]| {
            text.len().saturating_add(
                files
                    .iter()
                    .map(|file| file.uri().get().as_str().len())
                    .sum::<usize>(),
            )
        };
        let held = self
            .entries
            .iter()
            .map(|draft| size(&draft.request.text, &draft.request.files))
            .sum::<usize>();
        if self.entries.len() == MAX_QUEUED || held.saturating_add(size(&text, &files)) > MAX_BYTES
        {
            return Err("Follow-up queue is full (16 prompts / 16 MiB); draft kept");
        }
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("Follow-up identity exhausted; draft kept")?;
        self.entries.push_back(Draft {
            key: DraftKey(self.serial),
            sent: None,
            request: Request {
                session,
                text,
                files,
            },
            state: State::Ready,
            after: self.active_after.clone(),
        });
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub(crate) fn latest(&self) -> Option<&Draft> {
        self.entries
            .iter()
            .rev()
            .find(|draft| Some(&draft.request.session) == self.selected.as_ref())
    }

    pub(crate) fn remove(&mut self, key: DraftKey) {
        self.entries.retain(|draft| draft.key != key);
        self.revision = self.revision.wrapping_add(1);
    }

    /// The draft `key` went out as command `id`.
    pub(crate) fn sent(&mut self, key: DraftKey, id: CommandId) {
        if let Some(draft) = self.entries.iter_mut().find(|draft| draft.key == key) {
            draft.sent = Some(id);
        }
    }

    /// The draft `key` could not be handed to the backend: hold it paused.
    pub(crate) fn refuse(&mut self, key: DraftKey) {
        if let Some(draft) = self.entries.iter_mut().find(|draft| draft.key == key) {
            draft.state = State::Paused;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Settle the draft sent as command `id`; nothing else can match.
    pub fn acknowledge(&mut self, id: CommandId, custody: Custody) -> bool {
        let Some(draft) = self.entries.iter_mut().find(|draft| draft.sent == Some(id)) else {
            return false;
        };
        let key = draft.key;
        match custody {
            Custody::Accepted => self.remove(key),
            Custody::Unconfirmed => {
                draft.state = State::Unconfirmed;
                self.revision = self.revision.wrapping_add(1);
            }
            Custody::Refused => {
                draft.state = State::Paused;
                self.revision = self.revision.wrapping_add(1);
            }
        }
        true
    }

    pub(crate) fn next(&mut self) -> Option<(DraftKey, Request)> {
        if !self.connected
            || self
                .entries
                .iter()
                .any(|draft| matches!(draft.state, State::Sending | State::Unconfirmed))
        {
            return None;
        }
        if self.observed_running != Some(false) {
            return None;
        }
        let Some((completed, outcome)) = &self.completion else {
            return None;
        };
        let can_release = *outcome == Outcome::Succeeded
            || (self.steer_on_interrupt && *outcome == Outcome::Interrupted);
        if !can_release {
            return None;
        }
        self.steer_on_interrupt = false;
        let index = self
            .entries
            .iter()
            .position(|draft| Some(&draft.request.session) == self.selected.as_ref())?;
        let draft = self.entries.get(index)?;
        if draft.state != State::Ready || draft.after.as_ref() == Some(completed) {
            return None;
        }
        // Durable message identity survives a history refresh and also covers
        // work that completes before a running frame reaches the UI.
        for draft in &mut self.entries {
            if Some(&draft.request.session) == self.selected.as_ref() && draft.state == State::Ready
            {
                draft.after = Some(completed.clone());
            }
        }
        let draft = self.entries.get_mut(index)?;
        draft.state = State::Sending;
        self.revision = self.revision.wrapping_add(1);
        Some((draft.key, draft.request.clone()))
    }

    pub fn lines(&self, width: usize) -> Vec<String> {
        let selected: Vec<_> = self
            .entries
            .iter()
            .filter(|draft| Some(&draft.request.session) == self.selected.as_ref())
            .collect();
        if selected.is_empty() {
            return Vec::new();
        }
        let paused = selected.iter().any(|draft| draft.state == State::Paused);
        let uncertain = selected
            .iter()
            .any(|draft| draft.state == State::Unconfirmed);
        let action = if uncertain {
            "unconfirmed · Alt+R checks original"
        } else if paused {
            "paused · Alt+↑ edit · Alt+Delete cancel"
        } else {
            "Alt+↑ edit · Alt+Delete cancel"
        };
        let mut lines = vec![format!("Queued follow-ups ({}) · {action}", selected.len())];
        for draft in selected.iter().rev().take(2).rev() {
            let text = crate::transcript::markdown::literal(&draft.request.text).replace('\n', " ");
            lines.push(if draft.request.files.is_empty() {
                text
            } else {
                format!("{text} [{} images]", draft.request.files.len())
            });
        }
        lines
            .into_iter()
            .map(|line| grapt_client::cells::cut(&line, width))
            .collect()
    }
}

#[cfg(test)]
mod tests;
