//! Conversation editing is separate from prompt submission and file undo.
// Copyright 2025 OpenAI. Licensed under the Apache License, Version 2.0.
// Modified by Grapt: adapted app_backtrack.rs prompt reopening to the typed
// native API, exact-source reconciliation and bounded durable history reload.
use super::prepared::{Accepted, Cut, Done, PreparedCall, Route, SelectionStamp, Step};
use super::*;

/// The prompt a chooser showed for a rewind position. The rewind cuts
/// nothing unless the service selects that same prompt; `whole` is false
/// when the shown text was only the prompt's beginning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownPrompt {
    pub text: String,
    pub whole: bool,
}

impl ShownPrompt {
    fn matches(&self, prompt: &str) -> bool {
        if self.whole {
            prompt == self.text
        } else {
            prompt.starts_with(&self.text)
        }
    }
}

impl<C: Connection> Client<C> {
    /// Build `/rewind`: the preview of the `prompts`th most recent prompt,
    /// then the cut it selects. Nothing changes before the cut is answered.
    /// With `shown`, the cut runs only if the selected prompt is the one
    /// shown for that position.
    pub fn prepare_rewind(
        &mut self,
        prompts: u64,
        shown: Option<ShownPrompt>,
    ) -> Result<PreparedCall, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        if self.undo.uncertain.is_some() {
            return Err(ClientError::UndoUnconfirmed);
        }
        if self.rewind_uncertain.is_some() {
            return Err(ClientError::RewindUnconfirmed);
        }
        if self.pending.contains_key(&session) {
            return Err(ClientError::Unconfirmed);
        }
        let route = Route {
            body: Some(crate::wire::encode_rewind_preview(prompts)?),
            ..Route::new(Operation::SessionRewindPreview, Some(&session))
        };
        let stamp = self.selection_stamp;
        self.prepare_call(Step::RewindPreview(session.clone(), stamp, shown), route)
    }

    /// Apply the preview: next, the cut of exactly the previewed prompt.
    pub(super) fn accept_rewind_preview(
        &mut self,
        (session, stamp, shown): (SessionWireId, SelectionStamp, Option<ShownPrompt>),
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = answer?;
        self.still_selected(
            stamp,
            "The selection changed before the rewind; nothing was cut.",
        )?;
        let selection = crate::wire::decode_rewind_preview(&bytes)?;
        if selection.session != session || selection.prompt.len() > self.bounds.max_prompt_bytes {
            return Err(ClientError::Body {
                operation: Operation::SessionRewindPreview.operation_id(),
                reason: "selected prompt is foreign or exceeds the composer bound".into(),
            });
        }
        if shown.is_some_and(|shown| !shown.matches(&selection.prompt)) {
            return Err(ClientError::Body {
                operation: Operation::SessionRewindPreview.operation_id(),
                reason: "That position now names a different prompt, so nothing was cut. Open /checkpoints again to choose from the current history.".into(),
            });
        }
        let cut = Cut {
            body: crate::wire::encode_rewind(&selection)?,
            session,
            selection,
            stamp,
            retried: false,
        };
        self.cut_step(cut).map(Accepted::Next)
    }

    /// Apply the cut. One uncertain answer retries the identical cut, which
    /// the service reconciles; it cannot select another prompt or remove
    /// another exchange. No retry is sent once another selection followed.
    /// Until a verified receipt arrives the rewind stays unconfirmed, even
    /// when the retry is never sent.
    pub(super) fn accept_rewind(
        &mut self,
        mut cut: Cut,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let bytes = match answer {
            Ok(bytes) => bytes,
            Err(error) if !cut.retried && submission::uncertain(&error) => {
                self.rewind_uncertain = Some(cut.session.clone());
                if !self.unmoved(cut.stamp) {
                    return Err(ClientError::RewindUnconfirmed);
                }
                cut.retried = true;
                return self.cut_step(cut).map(Accepted::Next);
            }
            Err(_) if cut.retried => return Err(ClientError::RewindUnconfirmed),
            Err(error) => return Err(error),
        };
        if crate::wire::decode_rewound(&bytes, &cut.selection).is_err() {
            self.rewind_uncertain = Some(cut.session);
            return Err(ClientError::RewindUnconfirmed);
        }
        self.rewind_uncertain = None;
        if !self.unmoved(cut.stamp) {
            // The cut landed after another selection: the Session it was run
            // for is reloaded if it is shown again, and otherwise rebuilt when
            // it is next opened. Nothing else is touched, and the reopened
            // prompt is still handed back, never dropped.
            if self.selected.as_ref() == Some(&cut.session) {
                self.request_history();
            } else {
                self.views.remove(&cut.session);
            }
            return Ok(Accepted::Done(Done::Rewound(cut.selection.prompt)));
        }
        // Drop buffered frames from the old conversation before rebuilding it.
        self.connection.cancel_read();
        self.recovery.history = None;
        self.reset_history_window();
        self.views.remove(&cut.session);
        // The rebuilt conversation subscribes afresh, never as a resume.
        self.drop_resume();
        self.offer_resume();
        // Every resubscribe opens a fresh stream, which proves itself before
        // the reload reads the cut.
        self.stream_replaced();
        self.connection.resubscribe();
        // The recovery owner reloads the committed cut off the loop, once
        // the stream is proven, without replaying it or losing the prompt.
        self.request_history();
        Ok(Accepted::Done(Done::Rewound(cut.selection.prompt)))
    }

    fn cut_step(&mut self, cut: Cut) -> Result<PreparedCall, ClientError> {
        let session = cut.session.clone();
        let route = Route {
            body: Some(cut.body.clone()),
            ..Route::new(Operation::SessionRewind, Some(&session))
        };
        self.prepare_call(Step::Rewind(Box::new(cut)), route)
    }
}
