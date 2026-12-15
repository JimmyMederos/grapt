//! A lost reply retains the original submission until positively reconciled.
//! Editing the composer never replaces that identity or cancels admitted work.

use super::held_input::{Check, Confirm, PendingPrompt, Prompt};
use super::prepared::{Route, Step};
use super::*;
use crate::wire::SubmissionOrigin;
use grapt_api::wire::WireId;

impl<C: Connection> Client<C> {
    /// Send a new prompt or an exact retry. An edit of an unresolved prompt
    /// only checks its admission; it never sends either text automatically.
    pub fn submit_prompt(&mut self, text: &str) -> Result<(), ClientError> {
        self.submit_prompt_with_files(text, &[])
    }

    /// Keep exact image bytes alongside the stable identity through uncertain delivery.
    pub fn submit_prompt_with_files(
        &mut self,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
    ) -> Result<(), ClientError> {
        self.submit_with_origin(text, files, SubmissionOrigin::Composer)
    }

    /// A locally queued follow-up waits for any concurrently started execution.
    /// Its uncertain retry retains that delivery mode and never clears a composer.
    pub fn submit_queued_prompt(
        &mut self,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
    ) -> Result<(), ClientError> {
        self.submit_with_origin(text, files, SubmissionOrigin::Followup)
    }

    /// Prepared-seat input uses explicit provenance, including uncertain retries.
    pub fn submit_seat_startup(&mut self, text: &str) -> Result<(), ClientError> {
        self.submit_with_origin(text, &[], SubmissionOrigin::SeatStartup)
    }

    fn submit_with_origin(
        &mut self,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
        origin: SubmissionOrigin,
    ) -> Result<(), ClientError> {
        let check = match self.admit(text, files, origin)? {
            Admission::Edit(check) => check,
            Admission::Send {
                session,
                prompt,
                body,
            } => {
                let answer = self
                    .ingest(
                        Operation::Session(SessionOperation::Prompt),
                        Some(&session),
                        None,
                        Some(body),
                        None,
                        None,
                    )
                    .map(drop);
                match self.sent(session, prompt, answer)? {
                    Some(check) => check,
                    None => return Ok(()),
                }
            }
        };
        let confirmed = self.input_is_confirmed(&check);
        self.checked(&check, confirmed)
    }

    /// Explicitly retry this session's original text under its original id.
    /// Only an original human input matching the composer may clear it.
    /// Automated retries preserve human drafts even when their text is equal.
    pub fn retry_prompt(&mut self, composer: &str) -> Result<bool, ClientError> {
        let (original, files, origin) = self.held_original()?;
        self.submit_with_origin(&original, &files, origin)?;
        Ok(origin == SubmissionOrigin::Composer && original == composer)
    }

    /// Build a prompt's delivery to `session` as prepared steps: the prompt,
    /// then, if its answer is lost, the reads that may still confirm it. It
    /// settles as [`Done::Applied`], with every outcome `submit_prompt` would
    /// report. A prompt for a Session no longer selected is refused unsent.
    pub fn prepare_prompt(
        &mut self,
        session: &SessionWireId,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
        origin: SubmissionOrigin,
    ) -> Result<Accepted, ClientError> {
        if self.selected.as_ref() != Some(session) {
            return Err(ClientError::InvalidInput(
                "The Session changed before the prompt was sent; draft kept.",
            ));
        }
        self.prepare_admitted(text, files, origin, None)
    }

    /// Build `retry_prompt` as prepared steps. It settles as
    /// [`Done::Retried`], carrying whether the composer may be cleared.
    pub fn prepare_retry(&mut self, composer: &str) -> Result<Accepted, ClientError> {
        let (original, files, origin) = self.held_original()?;
        let clear = origin == SubmissionOrigin::Composer && original == composer;
        self.prepare_admitted(&original, &files, origin, Some(clear))
    }

    fn prepare_admitted(
        &mut self,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
        origin: SubmissionOrigin,
        retry: Option<bool>,
    ) -> Result<Accepted, ClientError> {
        match self.admit(text, files, origin)? {
            Admission::Edit(check) => self.prepare_check(check, false, retry),
            Admission::Send {
                session,
                prompt,
                body,
            } => {
                let route = Route {
                    body: Some(body),
                    ..Route::new(Operation::Session(SessionOperation::Prompt), Some(&session))
                };
                let step = Step::Prompt(Box::new(Prompt {
                    session: session.clone(),
                    prompt,
                    retry,
                }));
                self.prepare_call(step, route).map(Accepted::Next)
            }
        }
    }

    /// The next confirmation read: the pending list, then the newest history.
    fn prepare_check(
        &mut self,
        check: Check,
        history: bool,
        retry: Option<bool>,
    ) -> Result<Accepted, ClientError> {
        let session = check.session.clone();
        let route = if history {
            Route {
                page: Some(Page::First { order: "desc" }),
                ..Route::new(
                    Operation::Session(SessionOperation::MessageList),
                    Some(&session),
                )
            }
        } else {
            Route::new(
                Operation::Session(SessionOperation::PendingList),
                Some(&session),
            )
        };
        let step = Step::Confirm(Box::new(Confirm {
            check,
            history,
            retry,
        }));
        self.prepare_call(step, route).map(Accepted::Next)
    }

    /// A sent prompt's answer, applied as the synchronous send applies it.
    pub(super) fn accept_prompt(
        &mut self,
        prompt: Prompt,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let Prompt {
            session,
            prompt,
            retry,
        } = prompt;
        match self.sent(session, prompt, answer.map(drop))? {
            Some(check) => self.prepare_check(check, false, retry),
            None => Ok(Accepted::Done(settled(retry))),
        }
    }

    /// A confirmation read's answer. A failed or unreadable read never proves
    /// rejection: it only moves on to the next read, or concludes unconfirmed.
    pub(super) fn accept_confirm(
        &mut self,
        confirm: Confirm,
        answer: Result<Vec<u8>, ClientError>,
    ) -> Result<Accepted, ClientError> {
        let Confirm {
            check,
            history,
            retry,
        } = confirm;
        let holds = answer.is_ok_and(|bytes| {
            if history {
                check.history_holds(&bytes)
            } else {
                check.pending_holds(&bytes)
            }
        });
        if !holds && !history {
            return self.prepare_check(check, true, retry);
        }
        self.checked(&check, holds)
            .map(|()| Accepted::Done(settled(retry)))
    }

    /// The selected Session's held prompt: its text, files and origin.
    fn held_original(
        &self,
    ) -> Result<
        (
            String,
            Vec<grapt_api::wire::PromptInputFileAttachmentDto>,
            SubmissionOrigin,
        ),
        ClientError,
    > {
        let session = self.selected.as_ref().ok_or(ClientError::NoSelection)?;
        let held = self
            .submissions
            .pending
            .get(session)
            .ok_or(ClientError::NoUnconfirmedPrompt)?;
        Ok((held.text.clone(), held.files.clone(), held.origin))
    }

    /// Check a submission against the Session's state: send it under its
    /// identity, or, for an edit of a held prompt, only check the original.
    fn admit(
        &mut self,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
        origin: SubmissionOrigin,
    ) -> Result<Admission, ClientError> {
        let session = self.selected.clone().ok_or(ClientError::NoSelection)?;
        if self.submissions.undo.uncertain.is_some() {
            return Err(ClientError::UndoUnconfirmed);
        }
        self.submissions.undo.review_open = false;
        if self.submissions.rewind_uncertain.as_ref() == Some(&session) {
            return Err(ClientError::RewindUnconfirmed);
        }
        self.require_launch_preset()?;
        if self.catalogs.has_launch_effort() {
            return Err(ClientError::NotOffered {
                what: "launch reasoning effort has not been applied",
            });
        }
        if !self.ready_to_chat() {
            return Err(ClientError::SelectionIncomplete);
        }
        self.submissions.recovered = false;
        if let Some(held) = self.submissions.pending.get(&session) {
            if held.text != text || held.files != files || held.origin != origin {
                if !held.files.is_empty() {
                    return Err(ClientError::UnconfirmedEdit);
                }
                return Ok(Admission::Edit(Check {
                    id: held.id.clone(),
                    text: held.text.clone(),
                    origin: held.origin,
                    session,
                    edit: true,
                }));
            }
        }
        let (prompt, body) = self.draft_input(&session, text, files, origin)?;
        Ok(Admission::Send {
            session,
            prompt,
            body,
        })
    }

    /// Apply a sent prompt's answer: delivered, refused, or held under its
    /// identity with the check that may still confirm it.
    fn sent(
        &mut self,
        session: SessionWireId,
        prompt: PendingPrompt,
        answer: Result<(), ClientError>,
    ) -> Result<Option<Check>, ClientError> {
        match answer {
            Ok(()) => {
                self.submissions.pending.remove(&session);
                Ok(None)
            }
            Err(error) if uncertain(&error) => {
                let check = Check {
                    session: session.clone(),
                    id: prompt.id.clone(),
                    text: prompt.text.clone(),
                    origin: prompt.origin,
                    edit: false,
                };
                let text_only = prompt.files.is_empty();
                // A failed retry cannot erase the original uncertain request.
                self.submissions.pending.entry(session).or_insert(prompt);
                if text_only {
                    Ok(Some(check))
                } else {
                    Err(ClientError::Unconfirmed)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Conclude a check. A confirmed prompt is no longer held; an edit is
    /// refused either way, and a lost delivery is recovered only if confirmed.
    fn checked(&mut self, check: &Check, confirmed: bool) -> Result<(), ClientError> {
        if confirmed {
            self.submissions.pending.remove(&check.session);
        }
        match (check.edit, confirmed) {
            (true, true) => Err(ClientError::EarlierSubmitted),
            (true, false) => Err(ClientError::UnconfirmedEdit),
            (false, true) => {
                self.submissions.recovered = true;
                Ok(())
            }
            (false, false) => Err(ClientError::Unconfirmed),
        }
    }

    /// Whether `session` holds a prompt the service has not confirmed.
    pub fn holds_unconfirmed(&self, session: &SessionWireId) -> bool {
        self.submissions.has_pending(session)
    }

    pub fn has_unconfirmed_prompt(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|session| self.submissions.has_pending(session))
    }

    pub fn take_recovered(&mut self) -> bool {
        std::mem::take(&mut self.submissions.recovered)
    }

    pub(super) fn queued_inputs_unavailable(
        &mut self,
        session: &SessionWireId,
        error: ClientError,
    ) {
        if let Some(view) = self.store.views.get_mut(session) {
            view.queued.unavailable = Some(error.to_string().chars().take(512).collect());
        }
    }

    pub(super) fn install_queued_inputs(
        &mut self,
        session: &SessionWireId,
        bytes: &[u8],
    ) -> Result<(), ClientError> {
        let queued = crate::wire::queued_inputs(bytes, session)?;
        self.store
            .views
            .get_mut(session)
            .ok_or(ClientError::NoSelection)?
            .queued = queued;
        Ok(())
    }

    fn draft_input(
        &self,
        session: &SessionWireId,
        text: &str,
        files: &[grapt_api::wire::PromptInputFileAttachmentDto],
        origin: SubmissionOrigin,
    ) -> Result<(PendingPrompt, Vec<u8>), ClientError> {
        let id = match self.submissions.pending.get(session) {
            Some(held) => held.id.clone(),
            None => {
                let ids = self
                    .submissions
                    .input_ids
                    .as_ref()
                    .ok_or(ClientError::InputIdentityUnavailable)?;
                WireId::parse(format!("msg_{}", ids.mint().as_str()))
                    .ok_or(ClientError::InputIdentityUnavailable)?
            }
        };
        let body = crate::wire::encode_submission(text, &id, files, origin)?;
        let held_bytes = self
            .submissions
            .pending
            .iter()
            .filter(|(id, _)| *id != session)
            .map(|(_, held)| {
                held.text.len()
                    + held
                        .files
                        .iter()
                        .map(|file| file.uri().get().as_str().len())
                        .sum::<usize>()
            })
            .sum::<usize>();
        if held_bytes.saturating_add(body.len()) > 16 * 1024 * 1024 {
            return Err(ClientError::NotOffered {
                what: "unconfirmed drafts exceed 16 MiB; retry existing submissions first",
            });
        }

        if !self.submissions.has_pending(session)
            && self.submissions.pending.len() >= self.bounds.max_retained_sessions
        {
            return Err(ClientError::UnconfirmedElsewhere {
                held: self.submissions.pending.len(),
            });
        }
        Ok((
            PendingPrompt {
                text: text.to_owned(),
                files: files.to_vec(),
                id,
                origin,
            },
            body,
        ))
    }

    /// Both reads are bounded and scoped to the addressed session. A positive
    /// pending read covers admission before promotion; a later history read
    /// covers promotion between reads. Missing, paginated, malformed or failed
    /// reads never prove rejection: the request may still be in flight.
    fn input_is_confirmed(&mut self, check: &Check) -> bool {
        let pending = self.ingest(
            Operation::Session(SessionOperation::PendingList),
            Some(&check.session),
            None,
            None,
            None,
            None,
        );
        if pending.is_ok_and(|bytes| check.pending_holds(&bytes)) {
            return true;
        }
        self.ingest(
            Operation::Session(SessionOperation::MessageList),
            Some(&check.session),
            None,
            None,
            None,
            Some(Page::First { order: "desc" }),
        )
        .is_ok_and(|bytes| check.history_holds(&bytes))
    }
}

/// What an admitted submission does next.
enum Admission {
    /// Send the prompt under its identity.
    Send {
        session: SessionWireId,
        prompt: PendingPrompt,
        body: Vec<u8>,
    },
    /// An edit of a held prompt: only check whether the original landed.
    Edit(Check),
}

/// What a delivery that took effect settles as.
fn settled(retry: Option<bool>) -> Done {
    retry.map_or(Done::Applied, Done::Retried)
}

pub(super) fn uncertain(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Transport(error) if error.is_after_send()
            || matches!(error, TransportError::ResponseTooLarge { .. } | TransportError::NotUtf8 { .. })
    ) || matches!(
        error,
        ClientError::Status {
            status: 408 | 500..=599,
            ..
        }
    )
}
