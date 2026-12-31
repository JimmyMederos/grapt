//! Follows a command its call left running, and wakes its Session for the end.
//!
//! The end is a durable record the Session reads at its next Step, whoever
//! starts that. A Session idle on it is woken once, as [`super::agent_result`]
//! wakes a parent: decided while holding a reservation only an idle Session
//! gives, so commands ending together start one turn, and under what is left
//! of the last run's limits. A Session at work, or with a prompt to run, reads
//! the record itself.
//!
//! Until then the Session is parked: [`ParkedShells`] lists it from the moment
//! the call returns until the turn its command wakes has ended. That is what
//! keeps `grapt run` attached, so a headless Session is woken too. The model is
//! asked nothing meanwhile: at most its provider is asked to keep the prompt
//! cached, which adds nothing to the conversation. A run that fails, is stopped
//! or may start no further turn stops its commands: nobody would be told of
//! them.
//!
//! [`ParkedShells`]: crate::background_shell::ParkedShells
use std::time::Duration;

use super::agent_result::ResultWakeError;
use super::synthetic::TakenOver;
use super::*;
use crate::application::synthetic_input::{
    Scheduled, Synthetic, SyntheticAdmission, SyntheticRefusal,
};
use crate::background_shell::{record_id, BackgroundShell, Hold, ShellEnd};
use grapt_engine::wake_custody::WakeError;
use grapt_session::inbox::ShellWake;
use grapt_session::subagent::service::child_context_on;

const DESCRIPTION: &str = "Background command finished";
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// How long a wake may be refused without a turn running before it is left to
/// the next prompt.
const GIVE_UP: Duration = Duration::from_secs(60);

/// [`GIVE_UP`], which only a testkit build lets a test shorten.
fn give_up() -> Duration {
    #[cfg(feature = "loopback-provider-testkit")]
    if let Some(shortened) = std::env::var("GRAPT_TESTKIT_SHELL_WAKE_GIVE_UP_MS")
        .ok()
        .and_then(|raw| raw.parse().ok())
    {
        return Duration::from_millis(shortened);
    }
    GIVE_UP
}

/// What one try to wake a Session came to.
enum Woken {
    /// The record needs no wake: it was read, or waits for the user.
    Settled,
    /// A running turn, or one about to run, comes first.
    Waits,
    Started(Option<Scheduled>),
}

fn left_unread(detail: impl std::fmt::Display) {
    grapt_extensions::server_log::warn(format_args!(
        "a background command's result waits for its session's next prompt: {detail}"
    ));
}

impl ServerApplication {
    /// Whether a command `session` leaves running would wake it. A child
    /// Session's answer is delivered when its turn ends, so it is not woken.
    pub(crate) async fn wakes_for_shells(&self, session: &SessionId) -> bool {
        if self.coordination.prompt_mailbox.closing() {
            return false;
        }
        let session = session.clone();
        let child = self
            .inbox_gateway()
            .exclusive(move |inbox| child_context_on(inbox.store(), &session))
            .await;
        matches!(child, Ok(Ok(None)))
    }

    /// Park the Session on `shell` and follow it, whatever becomes of the
    /// call that started it.
    pub(crate) fn park_shell(&self, shell: BackgroundShell) {
        let parked = &self.coordination.parked_shells;
        let hold = parked.hold(shell.session.clone(), shell.task.clone());
        let application = self.clone();
        // Shutdown stops the command and waits for the hold.
        drop(tokio::spawn(async move {
            let session = shell.session.clone();
            application.follow_shell(shell, hold).await;
            // Whoever shows the Session learns that it waits no more.
            if let Err(error) = application.executor.queue_changed(&session) {
                grapt_extensions::server_log::warn(format_args!(
                    "session {session}: the end of its wait was not published: {error}"
                ));
            }
        }));
    }

    async fn follow_shell(&self, shell: BackgroundShell, mut hold: Hold) {
        let BackgroundShell {
            session,
            principal,
            task,
            command,
            ended,
        } = shell;
        let end = ended.await;
        let text = end.text(&task, &command);
        let record = match self
            .record_shell_end(&principal, &session, &task, text, &end)
            .await
        {
            Ok(record) => record,
            Err(error) => return left_unread(format_args!("it was not recorded: {error}")),
        };
        if !end.wakes() {
            return;
        }
        let mut closing = self
            .coordination
            .prompt_mailbox
            .spawn_custody
            .subscribe_closing();
        let mut delay = FIRST_RETRY;
        let mut refused_since = None;
        let wake_text = end.wake_text();
        while !hold.abandoned() && !self.coordination.prompt_mailbox.closing() {
            match self
                .wake_for_shell(&principal, &session, &record, wake_text)
                .await
            {
                Ok(Woken::Settled) => return,
                Ok(Woken::Started(scheduled)) => {
                    // Parked until that turn is over, so nothing finds the
                    // Session idle before it is active.
                    hold.waking();
                    if let Some(scheduled) = scheduled {
                        let _closed = scheduled.ended.await;
                    }
                    return;
                }
                Ok(Woken::Waits) => refused_since = None,
                Err(error) if error.passes() => {
                    let since = refused_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= give_up() {
                        return left_unread(error);
                    }
                }
                Err(ResultWakeError::Refused(
                    SyntheticRefusal::Held | SyntheticRefusal::Delivered,
                )) => return,
                Err(error) => {
                    left_unread(&error);
                    // No later command could wake it either.
                    if matches!(error, ResultWakeError::Limit(_)) {
                        self.stop_background_shells(&session).await;
                    }
                    return;
                }
            }
            tokio::select! {
                biased;
                _ = closing.wait_for(|closing| *closing) => return,
                () = hold.changed() => {}
                () = tokio::time::sleep(delay) => delay = (delay * 2).min(LAST_RETRY),
            }
        }
    }

    /// Admit the end as mail: no turn starts for it here. A busy store is
    /// asked again for a while, as nothing else tells of the end.
    async fn record_shell_end(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        task: &grapt_types::OperationId,
        text: String,
        end: &ShellEnd,
    ) -> Result<MessageId, ResultWakeError> {
        let input: MessageId = record_id(task).parse()?;
        let mut metadata = end.metadata(task);
        metadata["kind"] = json!(resume_budget::SHELL_RECORD);
        let mut delay = FIRST_RETRY;
        loop {
            let synthetic = Synthetic {
                session: session.clone(),
                input: input.clone(),
                text: text.clone(),
                description: Some(DESCRIPTION.to_owned()),
                metadata: Some(metadata.clone()),
                delivery: DeliveryMode::Steer,
                resume: false,
                admission: SyntheticAdmission::Ordinary,
            };
            match self.schedule_synthetic(principal.clone(), synthetic).await {
                Ok(_) => return Ok(input),
                Err(SyntheticRefusal::Unavailable(_))
                    if delay < LAST_RETRY && !self.coordination.prompt_mailbox.closing() =>
                {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn wake_for_shell(
        &self,
        principal: &SealedPrincipal,
        session: &SessionId,
        record: &MessageId,
        wake_text: &'static str,
    ) -> Result<Woken, ResultWakeError> {
        let running = || {
            let active = self.executor.active_executions();
            active.iter().any(|(active, _)| active == session)
        };
        // Held from before the record is read until its turn has ended, so
        // nothing else can start a turn on what is decided here.
        let wake = match self.coordination.wake_slots.reserve_if_idle(session) {
            Ok(Some(wake)) => wake,
            // A command its user typed, or a rewind, has the Session to itself
            // for as long as that takes.
            Err(WakeError::ExclusiveSession) => return Ok(Woken::Waits),
            Ok(None) if running() => return Ok(Woken::Waits),
            Ok(None) => return Err(ResultWakeError::Busy),
            Err(error) => return Err(error.into()),
        };
        let (reader, target, read) = (self.clone(), session.clone(), record.clone());
        let due = self
            .inbox_gateway()
            .exclusive(move |inbox| {
                let standing = inbox.shell_wake(&target, &read)?;
                if standing != ShellWake::Due {
                    return Ok(Err(standing));
                }
                let mut metadata = json!({
                    "kind": resume_budget::SHELL_RESULT,
                    "recordID": read.as_str(),
                });
                let spend =
                    resume_budget::continue_last_run(&reader, inbox, &target, &mut metadata)?;
                Ok::<_, ResultWakeError>(Ok((metadata, spend)))
            })
            .await??;
        let (metadata, spend) = match due {
            Ok(due) => due,
            Err(ShellWake::Waits) if !running() => return Err(ResultWakeError::Busy),
            Err(ShellWake::Waits) => return Ok(Woken::Waits),
            Err(ShellWake::Settled | ShellWake::Due) => return Ok(Woken::Settled),
        };
        // Unlike an agent's result, a command's belongs to the `grapt run`
        // that is still attached for it. Only a window that is gone may delay it.
        self.watched(session)?;
        let synthetic = Synthetic {
            session: session.clone(),
            input: format!("{}{}", grapt_types::inbox::SHELL_WAKE, record.as_str()).parse()?,
            text: wake_text.to_owned(),
            description: Some(DESCRIPTION.to_owned()),
            metadata: Some(metadata),
            delivery: DeliveryMode::Steer,
            resume: true,
            admission: SyntheticAdmission::ShellResult(record.clone()),
        };
        let taken = TakenOver {
            wake: Some(wake),
            spend,
        };
        let (_, scheduled) = self
            .schedule_taking_over(principal.clone(), synthetic, taken)
            .await?;
        Ok(Woken::Started(scheduled))
    }

    /// What the end of a run means for the commands it left running: they go
    /// on only while a turn may still be started for them.
    pub(super) async fn settle_background_shells(&self, session: &SessionId, succeeded: bool) {
        let parked = &self.coordination.parked_shells;
        if !parked.holds(session) {
            // An answer may wait for this turn to end.
            return parked.nudge();
        }
        if succeeded {
            let (reader, target) = (self.clone(), session.clone());
            let limits = self
                .inbox_gateway()
                .exclusive(move |inbox| {
                    resume_budget::continue_last_run(&reader, inbox, &target, &mut json!({}))
                        .map(|_| ())
                })
                .await;
            match limits {
                Ok(Err(refusal)) if !refusal.passes() => left_unread(refusal),
                Ok(_) | Err(_) => {
                    self.keep_parked_prompt(session);
                    return parked.nudge();
                }
            }
        }
        self.stop_background_shells(session).await;
    }

    /// Keep the prompt `session` stopped at cached until its next turn starts,
    /// nothing is left to wake it, or the service closes.
    fn keep_parked_prompt(&self, session: &SessionId) {
        let Some(kept) = self.coordination.parked_shells.follow(session) else {
            return;
        };
        let (application, session) = (self.clone(), session.clone());
        // Whichever ends first drops the others, and a call in flight with them.
        drop(tokio::spawn(async move {
            let custody = &application.coordination.prompt_mailbox.spawn_custody;
            let mut closing = custody.subscribe_closing();
            tokio::select! {
                biased;
                _ = closing.wait_for(|closing| *closing) => {}
                () = application.coordination.parked_shells.resumed(&session, &kept) => {}
                () = application.executor.keep_prompt_cached(&session, &kept) => {}
            }
        }));
    }

    /// Stop every command `session` left running; none of them wakes it.
    pub(crate) async fn stop_background_shells(&self, session: &SessionId) {
        self.coordination.parked_shells.abandon(session);
        if let Err(error) = self.executor.stop_background_shells(session).await {
            grapt_extensions::server_log::warn(format_args!(
                "session {session}: background commands were not confirmed stopped: {error}"
            ));
        }
    }
}
