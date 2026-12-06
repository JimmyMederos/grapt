//! Human submissions in flight, and the ones typed while one is in flight.
//!
//! Enter takes the text out of the composer at once, so typing during the
//! round trip starts a new draft instead of extending the one being sent, and
//! accepted text is never left where Enter could send it again. Enter while a
//! submission is in flight queues the new text behind it; the queue sends in
//! order as each submission is confirmed. A refusal holds the queue with the
//! refused text at its head; Enter on an empty draft sends it again.
//!
//! The Tab follow-up queue is a different contract: it waits for the running
//! work to finish successfully, while text queued here is sent the moment the
//! previous submission is confirmed, exactly as an immediate Enter would be.
use grapt_client::wire::SessionWireId;
use std::collections::VecDeque;

const MAX_WAITING: usize = 16;
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct Waiting {
    pub(crate) session: Option<SessionWireId>,
    pub(crate) text: String,
}

#[derive(Default)]
pub struct Sending {
    /// The text in flight and the Session it was typed for.
    in_flight: Option<(String, Option<SessionWireId>)>,
    waiting: VecDeque<Waiting>,
    pub(crate) held: bool,
    pub(crate) selected: Option<SessionWireId>,
    revision: u64,
}

impl Sending {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn waiting_count(&self) -> usize {
        self.waiting.len()
    }

    /// Something is in flight or waiting, so new text must go behind it.
    pub fn busy(&self) -> bool {
        self.in_flight.is_some() || !self.waiting.is_empty()
    }

    /// The held head entry belongs to a Session other than the selected one.
    pub(crate) fn held_elsewhere(&self) -> bool {
        self.held
            && self
                .waiting
                .front()
                .is_some_and(|entry| entry.session != self.selected)
    }

    /// The held head entry was typed before any Session existed and none
    /// accepted it: it is sent nowhere until the operator edits it.
    pub(crate) fn held_unbound(&self) -> bool {
        self.held_elsewhere() && self.waiting.front().is_some_and(|e| e.session.is_none())
    }

    /// Removes the held head entry, for a refusal that resending cannot cure.
    pub(crate) fn take_held(&mut self) -> Option<String> {
        if !self.held {
            return None;
        }
        let entry = self.waiting.pop_front()?;
        if self.waiting.is_empty() {
            self.held = false;
        }
        self.revision = self.revision.wrapping_add(1);
        Some(entry.text)
    }

    pub fn observe(&mut self, selected: Option<SessionWireId>) {
        if self.selected != selected {
            self.selected = selected;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(crate) fn start(&mut self, text: String) {
        self.in_flight = Some((text, self.selected.clone()));
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn queue(&mut self, text: String) -> Result<(), &'static str> {
        // The in-flight text counts: a refusal puts it back in the queue,
        // which must still fit the bound.
        let in_flight = self.in_flight.as_ref().map(|(text, _)| text.len());
        let entries = self.waiting.len() + usize::from(in_flight.is_some());
        let held: usize = self
            .waiting
            .iter()
            .map(|entry| entry.text.len())
            .sum::<usize>()
            + in_flight.unwrap_or(0);
        if entries >= MAX_WAITING || held.saturating_add(text.len()) > MAX_BYTES {
            return Err("Send queue is full (16 prompts / 16 MiB); draft kept");
        }
        self.waiting.push_back(Waiting {
            session: self.selected.clone(),
            text,
        });
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// Records the outcome of `text`; returns it when this queue sent it and
    /// the service refused it, so the caller can give it back.
    pub(crate) fn settle(&mut self, text: &str, accepted: bool) -> Option<Waiting> {
        if self.in_flight.as_ref().map(|(sent, _)| sent.as_str()) != Some(text) {
            return None;
        }
        let sent = self.in_flight.take();
        self.revision = self.revision.wrapping_add(1);
        if accepted {
            // A prompt typed before any Session existed, as in a new
            // directory, was accepted in the Session it made, which is the
            // one shown with its acceptance: text queued behind it, before
            // any Session existed too, belongs there. Any other selection
            // holds the draft that would have made one unsent, never
            // accepted, so it never binds them.
            if let (Some((_, None)), Some(made)) = (&sent, &self.selected) {
                for entry in self.waiting.iter_mut().filter(|e| e.session.is_none()) {
                    entry.session = Some(made.clone());
                }
            }
            return None;
        }
        self.held = true;
        sent.map(|(text, session)| Waiting { session, text })
    }

    /// Puts refused text back at the head of the queue, held, still bound to
    /// the Session it was typed for.
    pub(crate) fn requeue(&mut self, entry: Waiting) {
        self.waiting.push_front(entry);
        self.held = true;
        self.revision = self.revision.wrapping_add(1);
    }

    /// The next text to send, when nothing is in flight and the queue is not held.
    pub(crate) fn next(&mut self) -> Option<String> {
        if self.held || self.in_flight.is_some() {
            return None;
        }
        let entry = self.waiting.front()?;
        if entry.session != self.selected {
            // Text typed for one Session never goes to another. A selection
            // not yet known again, as during a resync, is waited out; only a
            // different Session holds the queue.
            if self.selected.is_some() {
                self.held = true;
                self.revision = self.revision.wrapping_add(1);
            }
            return None;
        }
        let entry = self.waiting.pop_front()?;
        self.revision = self.revision.wrapping_add(1);
        Some(entry.text)
    }

    pub(crate) fn resume(&mut self) -> bool {
        if !self.held || self.waiting.is_empty() || self.held_elsewhere() {
            return false;
        }
        self.held = false;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some((text, _)) = &self.in_flight {
            lines.push(format!("Sending · {}", one_line(text)));
        }
        if !self.waiting.is_empty() {
            let state = if self.held_unbound() {
                "held · typed before a Session existed · Alt+↑ edits · Alt+Delete discards"
            } else if self.held_elsewhere() {
                "held for another Session · switch back to send · Alt+Delete discards it"
            } else if self.held {
                "held · Enter on an empty draft sends it · Alt+↑ edits · Alt+Delete discards · both act before follow-ups"
            } else {
                "sends after the one before is confirmed"
            };
            lines.push(format!(
                "Waiting to send ({}) · {state}",
                self.waiting.len()
            ));
            for entry in self.waiting.iter().take(2) {
                lines.push(one_line(&entry.text));
            }
        }
        lines
            .into_iter()
            .map(|line| grapt_client::cells::cut(&line, width))
            .collect()
    }
}

fn one_line(text: &str) -> String {
    crate::transcript::markdown::literal(text).replace('\n', " ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn text_queued_before_any_session_binds_only_where_its_first_prompt_landed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (made, other) = ("ses_made", "ses_other");
        for (selected, accepted, sent) in [(made, true, true), (other, false, false)] {
            let mut sending = super::Sending::default();
            sending.start("makes the session".into());
            sending.queue("typed meanwhile".into())?;
            sending.observe(Some(grapt_client::wire::session_id(selected)?));
            if let Some(refused) = sending.settle("makes the session", accepted) {
                sending.requeue(refused);
            }
            assert_eq!(
                sending.resume() || sending.next().is_some(),
                sent,
                "{selected}"
            );
            assert_eq!(sending.held_unbound(), !sent, "{selected}");
        }
        Ok(())
    }
}
