//! Wakes an idle Session for the answer to a question it did not wait for.
//!
//! The answer is a durable record, committed with the question's settlement,
//! that the Session reads at its next Step, whoever starts that. The record
//! itself never starts one: a Session at work, or with a prompt to run, reads
//! it there. One that is idle is woken once: decided while holding a
//! reservation only an idle Session gives, and under what is left of the last
//! run's limits. An answer is its user's own act, so unlike a background
//! command's end it needs no window, and goes on after a run that failed. A stop made
//! after it keeps it for the next prompt.
//!
//! What a service recorded and did not deliver is owed by the next one: see
//! [`ServerApplication::wake_for_unread_answers`].
use std::time::Duration;

use super::agent_result::ResultWakeError;
use super::synthetic::TakenOver;
use super::*;
use crate::application::synthetic_input::{Synthetic, SyntheticAdmission, SyntheticRefusal};
use grapt_engine::wake_custody::WakeError;
use grapt_session::inbox::QuestionWake;
use grapt_types::FormId;

const TEXT: &str = "The user settled a question you asked. What they said is delivered with this \
                    turn. Continue the task with it.";
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// How long a wake may be refused without a turn running before the answer is
/// left to the next prompt.
const GIVE_UP: Duration = Duration::from_secs(60);

/// How many Sessions a service that starts wakes at once.
const MAX_RECOVERING: usize = 16;

fn unlisted(detail: impl std::fmt::Display) {
    grapt_extensions::server_log::warn(format_args!(
        "startup: unread answers could not be listed and wait for a prompt: {detail}"
    ));
}

fn left_unread(session: &SessionId, detail: impl std::fmt::Display) {
    grapt_extensions::server_log::warn(format_args!(
        "session {session}: an answer waits for the next prompt: {detail}"
    ));
}

impl ServerApplication {
    /// See that `session` reads what its user said to `question`, whatever
    /// becomes of the request that settled it. A form that left no record, as
    /// one its call waited for, asks for nothing.
    pub(crate) fn wake_for_answer(
        &self,
        principal: SealedPrincipal,
        session: SessionId,
        question: FormId,
    ) {
        let application = self.clone();
        // Not waited for at shutdown: the record is durable, and the next
        // service wakes the Session for it.
        drop(tokio::spawn(async move {
            application
                .follow_answer(&principal, &session, &question)
                .await;
        }));
    }

    /// Wake every Session an earlier service left with an unread answer, a few
    /// at a time. A record nobody issued for an answer is named and passed over.
    pub(crate) fn wake_for_unread_answers(&self, principal: SealedPrincipal) {
        let application = self.clone();
        drop(tokio::spawn(async move {
            let mut following = tokio::task::JoinSet::new();
            let mut after = None;
            loop {
                let page = application
                    .inbox_gateway()
                    .exclusive(move |inbox| inbox.unread_answers(after.as_deref()))
                    .await;
                let page = match page {
                    Ok(Ok(page)) => page,
                    Ok(Err(error)) => break unlisted(error),
                    Err(error) => break unlisted(error),
                };
                for skipped in page.skipped {
                    grapt_extensions::server_log::warn(format_args!("startup: {skipped}"));
                }
                for (session, question) in page.questions {
                    if following.len() >= MAX_RECOVERING {
                        following.join_next().await;
                    }
                    let (application, principal) = (application.clone(), principal.clone());
                    following.spawn(async move {
                        application
                            .follow_answer(&principal, &session, &question)
                            .await;
                    });
                }
                if page.next.is_none() || application.coordination.prompt_mailbox.closing() {
                    break;
                }
                after = page.next;
            }
            while following.join_next().await.is_some() {}
        }));
    }

    async fn follow_answer(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        question: &FormId,
    ) {
        let custody = &self.coordination.prompt_mailbox.spawn_custody;
        let mut closing = custody.subscribe_closing();
        let mut turns = self.coordination.parked_shells.changes();
        let mut delay = FIRST_RETRY;
        let mut refused_since = None;
        while !self.coordination.prompt_mailbox.closing() {
            match self.try_answer(principal, session, question).await {
                Ok(true) => return,
                // A turn at work reads the record, or ends and is asked again.
                Ok(false) => refused_since = None,
                Err(error) if error.passes() => {
                    let since = refused_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= GIVE_UP {
                        return left_unread(session, error);
                    }
                }
                Err(ResultWakeError::Refused(SyntheticRefusal::Delivered)) => return,
                Err(error) => return left_unread(session, error),
            }
            tokio::select! {
                biased;
                _ = closing.wait_for(|closing| *closing) => return,
                Ok(()) = turns.changed() => {}
                () = tokio::time::sleep(delay) => delay = (delay * 2).min(LAST_RETRY),
            }
        }
    }

    /// Whether the answer needs no more: a turn was given it, or starts on it.
    async fn try_answer(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        question: &FormId,
    ) -> Result<bool, ResultWakeError> {
        let standing = self.answer_standing(session, question).await?;
        if standing == QuestionWake::Settled {
            return Ok(true);
        }
        // Held from before the record is read again until its turn has ended,
        // so nothing else can start a turn on what is decided here.
        let wake = match self.coordination.wake_slots.reserve_if_idle(session) {
            Ok(Some(wake)) => wake,
            // A command its user typed, or a rewind, has the Session to itself
            // for as long as that takes.
            Err(WakeError::ExclusiveSession) => return Ok(false),
            Ok(None) => {
                let active = self.executor.active_executions();
                return match active.iter().any(|(active, _)| active == session) {
                    true => Ok(false),
                    false => Err(ResultWakeError::Busy),
                };
            }
            Err(error) => return Err(error.into()),
        };
        let (reader, target, asked) = (self.clone(), session.clone(), question.clone());
        let due = self
            .inbox_gateway()
            .exclusive(move |inbox| {
                let input = match inbox.question_wake(&target, &asked)? {
                    QuestionWake::Settled => return Ok(None),
                    QuestionWake::Waits => return Err(ResultWakeError::Busy),
                    QuestionWake::Due(input) => input,
                };
                let mut metadata = json!({
                    "kind": resume_budget::QUESTION_RESULT,
                    "questionID": asked.as_str(),
                });
                let spend =
                    resume_budget::continue_last_run(&reader, inbox, &target, &mut metadata)?;
                Ok::<_, ResultWakeError>(Some((input, metadata, spend)))
            })
            .await??;
        let Some((input, metadata, spend)) = due else {
            return Ok(true);
        };
        let synthetic = Synthetic {
            session: session.clone(),
            input,
            text: TEXT.to_owned(),
            description: Some("Question answered".to_owned()),
            metadata: Some(metadata),
            delivery: DeliveryMode::Steer,
            resume: true,
            admission: SyntheticAdmission::Answer(question.clone()),
        };
        let taken = TakenOver {
            wake: Some(wake),
            spend,
        };
        self.schedule_taking_over(principal.clone(), synthetic, taken)
            .await?;
        Ok(true)
    }

    async fn answer_standing(
        &self,
        session: &SessionId,
        question: &FormId,
    ) -> Result<QuestionWake, ResultWakeError> {
        let (session, question) = (session.clone(), question.clone());
        Ok(self
            .inbox_gateway()
            .exclusive(move |inbox| inbox.question_wake(&session, &question))
            .await??)
    }

    /// Withdraw every question `session` has open: its user stopped it, so no
    /// answer is wanted any more.
    pub(crate) fn withdraw_questions(
        &self,
        session: &SessionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.ensure_session_writer(session)?;
        let (owner, hub, now) = (
            session.clone(),
            Arc::clone(&self.hub),
            self.clock.now().as_millis(),
        );
        blocking(|| {
            self.inbox_gateway().exclusive_blocking(move |inbox| {
                crate::questions::withdraw_open_on(inbox, &hub, &owner, now)
            })
        })??;
        Ok(())
    }
}
