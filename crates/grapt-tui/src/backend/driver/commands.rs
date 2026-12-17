//! Command intake, dispatch and per-command status reporting.
use super::Driver;
use crate::backend::{
    activity::selected_running, closing, commands, first_prompt, import, interrupt, setup, Command,
    CommandId, QuitReply,
};
use grapt_client::{wire::SessionWireId, ClientError};

/// A startup read asked while a startup attachment runs or waits joins it.
const JOINED: &str = "Startup reads already running; draft editable";

impl Driver<'_> {
    pub(super) fn read_commands(&mut self) {
        // Adjacent view requests have no effects between them: attach only the
        // newest one. Preserve ordering around submissions, replies and stops:
        // commands behind a reply or open wait for it, a Quit never does.
        // Commands never wait for the UI to take a view: a full chunk leaves
        // a backlog, and the next pass begins without sleeping.
        self.dispatch.fill(&self.commands, self.updates);
        // A provider connected while startup is paused or unresolved: its
        // retry takes the lane before any command is handed out, though
        // never ahead of a quit already asked.
        let refresh = !self.dispatch.lane.quitting() && self.updates.refresh_requested();
        let retrying = self.launch.awaiting_retry();
        if refresh && retrying && !self.updates.quit_waiting() {
            let result = self.refresh_models();
            self.record_command_result(result);
            self.projection.mark_dirty();
        }
        let holders = closing::Holders {
            ledger: &mut self.ledger,
            selection: &mut self.projection.selection,
            pages: &mut self.pages,
            roster: &mut self.catalog.roster,
            models: &mut self.catalog.models,
            usage: &mut self.catalog.usage,
            status: &mut self.status,
        };
        let mut batch =
            self.dispatch
                .lane
                .next(&self.commands, self.updates, (&self.client, holders));
        if refresh && !retrying {
            batch.insert(0, self.updates.envelope(Command::RefreshModels));
        }
        let count = batch.len();
        for (index, (id, command)) in batch.into_iter().enumerate() {
            self.dispatch.set_batch_left(count - index - 1);
            self.handle_command(id, command);
        }
        self.dispatch.set_batch_left(0);
    }

    fn handle_command(&mut self, id: CommandId, command: Command) {
        // Each command's results leave their holders before the next
        // command runs, so none can replace another's.
        self.collect_results();
        self.projection.mark_dirty();
        if let Some(notice) = self.work.submissions.cancel_for(&mut self.client, &command) {
            self.status = notice;
        }
        self.pages.asked(id, &command);
        let literal_startup = matches!(&command, Command::StartupPrompt(_));
        let result = match command {
            Command::Followup(request) if self.work.stops.pending_for(Some(&request.session)) => {
                self.work.followups.result = Some((id, crate::followups::Custody::Refused));
                Err(interrupt::submission_refused())
            }
            Command::Followup(request) => {
                self.send_followup(id, request);
                return;
            }
            // Asked before the latest attachment settled, however long it
            // waited behind other commands: that attachment answered it, and
            // its settled note stays.
            Command::StartupRead if self.launch.already_answered(id) => return,
            Command::StartupRead => {
                if !self.retry_startup() {
                    self.status = JOINED.into();
                }
                return;
            }
            Command::SubmitImages(prompt) => {
                self.submit_images(id, prompt);
                return;
            }
            Command::Submit(text) | Command::StartupPrompt(text) => {
                self.submit_text(id, text, literal_startup);
                return;
            }
            Command::Checkpoint(rewind) => {
                self.work.submissions.shown = Some(rewind.shown);
                self.submit_text(id, rewind.text, false);
                self.work.submissions.shown = None;
                return;
            }
            Command::Retry(text) => {
                self.retry_prompt(id, text);
                return;
            }
            Command::Select(request) => {
                self.select(id, &request);
                return;
            }
            command @ (Command::Interrupt(_)
            | Command::InterruptAndResume(_)
            | Command::InterruptSession(_)) => {
                self.status = self
                    .work
                    .stops
                    .dispatch(&mut self.client, command, None, &self.wake);
                return;
            }
            Command::Quit(reply) => {
                self.quit(reply);
                return;
            }
            Command::RefreshModels => self.refresh_models(),
            Command::Models => {
                // Copy the bounded catalog only on an explicit user request.
                self.catalog.request_models();
                Ok(())
            }
            Command::Commands => {
                self.client.open_commands();
                Ok(())
            }
            Command::Roster => {
                self.catalog.open_roster(&self.client);
                Ok(())
            }
            Command::StateEngine(request) => {
                self.workspace.request_stateengine(request);
                Ok(())
            }
            Command::Model(_) if !self.launch.attached() => {
                self.catalog.refuse_model(id);
                Err(ClientError::SelectionIncomplete)
            }
            command @ (Command::Reply(..)
            | Command::Browse(_)
            | Command::ChooseAgent(_)
            | Command::Model(_)
            | Command::SessionSearch(_)
            | Command::ManageSession(_)
            | Command::Form(_)
            | Command::UsageDays
            | Command::RevokeGrant(_)) => {
                self.dispatch
                    .lane
                    .start((&mut self.client, &mut self.polls.reads), id, command);
                return;
            }
        };
        self.record_command_result(result);
    }

    /// Open a Session: its pages, startup and roster start over.
    fn select(&mut self, id: CommandId, request: &crate::backend::Selection) {
        self.pages.clear();
        self.launch.enter_manual();
        self.catalog.clear_roster();
        self.dispatch.lane.open(
            (&mut self.client, &mut self.polls.reads),
            self.launch.directory_mut(),
            id,
            &request.id,
        );
    }

    pub(super) fn refresh_models(&mut self) -> Result<(), ClientError> {
        self.catalog.request_connections();
        if self.launch.awaiting_retry() {
            // A provider just connected: startup retries on the lane.
            self.retry_startup();
            Ok(())
        } else {
            let bridge = self.client.peer_mut();
            bridge
                .sessions_dirty
                .store(true, std::sync::atomic::Ordering::Release);
            bridge
                .authority_dirty
                .store(true, std::sync::atomic::Ordering::Release);
            self.client.refresh_connection_catalog()
        }
    }

    pub(super) fn record_command_result(&mut self, result: Result<(), ClientError>) {
        self.status = match result {
            // A paused startup's note says why and how to retry; a command
            // that only read or showed something does not replace it.
            Ok(()) if self.launch.readiness() == crate::launch::Readiness::Paused => return,
            Ok(()) => "Connected".into(),
            Err(error) if self.launch.readiness() == crate::launch::Readiness::Paused => {
                if self.client.peer_mut().read_health.transient(&error) {
                    self.launch
                        .schedule_transient_retry(tokio::time::Instant::now());
                }
                setup::paused(&error, self.launch.has_retry())
            }
            Err(error) if self.client.peer_mut().read_health.transient(&error) => {
                "Connected".into()
            }
            Err(error) => error.to_string(),
        };
    }

    fn submit_images(&mut self, id: CommandId, prompt: crate::images::Prompt) {
        // A command carries no images; the draft and its images are kept.
        if commands::is_shell(&prompt.text) {
            self.work.submissions.image_result = Some((id, crate::images::Settlement::Rejected));
            self.work.submissions.outcome = Some((
                id,
                (
                    prompt.text,
                    crate::backend::SubmissionSettlement::Refused(None),
                    true,
                ),
            ));
            self.record_command_result(Err(ClientError::InvalidInput(
                "A !command cannot carry images; remove them, or start with !! to send the text as a message. Draft kept.",
            )));
            return;
        }
        if !self.launch.can_submit() || self.work.stops.pending_for(self.client.selected()) {
            self.work.submissions.image_result = Some((id, crate::images::Settlement::Rejected));
            self.work.submissions.outcome = Some((
                id,
                (
                    prompt.text,
                    crate::backend::SubmissionSettlement::Refused(None),
                    true,
                ),
            ));
            let error = self.work.submission_refusal(self.client.selected());
            self.record_command_result(Err(error));
            return;
        }
        let dispatched = self
            .work
            .submissions
            .submit_image(&mut self.client, prompt, id);
        self.apply_dispatch(id, dispatched);
        self.deliver();
    }

    fn submit_text(&mut self, id: CommandId, text: String, literal_startup: bool) {
        if !self.launch.can_submit() || self.work.stops.pending_for(self.client.selected()) {
            self.work.submissions.outcome = Some((
                id,
                (
                    text,
                    crate::backend::SubmissionSettlement::Refused(None),
                    !literal_startup,
                ),
            ));
            let error = self.work.submission_refusal(self.client.selected());
            self.record_command_result(Err(error));
            return;
        }
        if !literal_startup && commands::is_shell(&text) {
            if let Some(refusal) = self.work.shell_refusal(self.client.selected()) {
                self.work.submissions.outcome = Some((
                    id,
                    (
                        text,
                        crate::backend::SubmissionSettlement::Refused(None),
                        true,
                    ),
                ));
                self.record_command_result(Err(refusal));
                return;
            }
        }
        if !literal_startup && import::matches(&text) {
            let ready = self.client.peer_mut().connection().state.streaming()
                && !selected_running(&self.client)
                && self.client.catalog_validated()
                && !self.client.operator_request_pending()
                && !self.work.submissions.preparing();
            let done = self.work.imports.start(
                &self.client,
                &self.config,
                text,
                self.wake.clone(),
                (ready, id),
            );
            self.status = done.notice.clone();
            self.work.submissions.command = Some((id, done));
            return;
        }
        let dispatched = self
            .work
            .submissions
            .submit(&mut self.client, text, literal_startup, id);
        self.apply_dispatch(id, dispatched);
        self.deliver();
    }

    fn apply_dispatch(&mut self, id: CommandId, dispatched: first_prompt::Dispatch) {
        self.status = dispatched.notice;
        if let Some((movement, changed)) = dispatched.navigation {
            self.pages.moved(id, movement, changed);
        }
        if let Some(shell) = dispatched.shell {
            self.status = match self.work.shells.start(&mut self.client, shell, &self.wake) {
                Ok(notice) => notice,
                // Nothing ran: the composer keeps the draft.
                Err(error) => match &mut self.work.submissions.command {
                    Some((origin, done)) if *origin == id => {
                        done.shell_not_started(&error);
                        done.notice.clone()
                    }
                    _ => error.to_string(),
                },
            };
        }
        if let Some(done) = dispatched.planned {
            self.dispatch
                .lane
                .plan((&mut self.client, &mut self.polls.reads), id, done);
        }
        self.catalog.set_models(dispatched.models);
    }

    /// Send a queued follow-up on the lane, unless it cannot be sent now.
    fn send_followup(&mut self, id: CommandId, request: crate::followups::Request) {
        let ready = first_prompt::ready(&self.client, self.launch.readiness())
            && !self.work.submissions.preparing();
        if let Some(refusal) = self
            .work
            .followups
            .refuse(&self.client, &request, (ready, id))
        {
            self.record_command_result(Err(refusal));
            return;
        }
        let command = Command::Followup(request);
        self.dispatch
            .lane
            .start((&mut self.client, &mut self.polls.reads), id, command);
        self.settle_submissions();
    }

    fn retry_prompt(&mut self, id: CommandId, text: String) {
        // A refused retry still settles, or the composer waits on it forever.
        let refusal = if !self.launch.can_submit() {
            ClientError::SelectionIncomplete
        } else if self.work.stops.pending_for(self.client.selected()) {
            self.work
                .submissions
                .retry_result(self.client.selected(), false);
            interrupt::submission_refused()
        } else {
            self.dispatch.lane.start(
                (&mut self.client, &mut self.polls.reads),
                id,
                Command::Retry(text),
            );
            self.settle_submissions();
            return;
        };
        self.work.submissions.outcome = Some((
            id,
            (
                text,
                crate::backend::SubmissionSettlement::Refused(None),
                true,
            ),
        ));
        self.record_command_result(Err(refusal));
    }

    /// Create a waiting draft's Session, then send a ready prompt, once the
    /// lane is free. None is sent while a quit waits: it is settled unsent.
    pub(super) fn deliver(&mut self) {
        if self.dispatch.lane.busy() {
            return;
        }
        if self.dispatch.is_closing() {
            self.work.submissions.cancel_held();
            return;
        }
        // A prompt staged from MCP content waits for every command queued
        // behind it, which may move the selection; a draft for a Session
        // no longer selected is then kept unsent.
        let fenced = self.dispatch.fenced(self.updates);
        if let Some(draft) = self.work.submissions.take_drafting(fenced) {
            self.dispatch
                .lane
                .draft((&mut self.client, &mut self.polls.reads), draft);
            self.settle_submissions();
            if self.dispatch.lane.busy() {
                return;
            }
        }
        match self.work.submissions.take_ready(&self.client) {
            Some(Ok(ready)) => {
                self.dispatch
                    .lane
                    .deliver((&mut self.client, &mut self.polls.reads), ready);
                self.settle_submissions();
            }
            Some(Err(notice)) => {
                self.status = notice.to_string();
                self.projection.mark_dirty();
            }
            None => {}
        }
    }

    /// Hand settled submissions to their holders, each collected before the
    /// next so none replaces another, nor a result already waiting.
    pub(super) fn settle_submissions(&mut self) {
        self.collect_results();
        let submitted = self.dispatch.lane.take_submissions();
        for drafted in submitted.drafts {
            self.status = self.work.submissions.drafted(&self.client, drafted);
            self.projection.mark_dirty();
            self.collect_results();
        }
        for (id, done) in submitted.operator {
            self.status = self.work.submissions.operate(&mut self.client, id, done);
            self.projection.mark_dirty();
            self.collect_results();
        }
        for delivered in submitted.deliveries {
            let (notice, started) = self.work.submissions.delivered(&self.client, delivered);
            self.status = notice;
            self.dispatch.note_started(started);
            self.projection.mark_dirty();
            self.collect_results();
        }
        if let Some(attached) = submitted.startup {
            self.startup_settled(attached);
            self.collect_results();
        }
        for retry in submitted.retries {
            let (result, started) = self.work.submissions.retried(&self.client, retry);
            self.dispatch.note_started(started);
            self.record_command_result(result);
            self.projection.mark_dirty();
            self.collect_results();
        }
        for followup in submitted.followups {
            let (result, started) = self.work.followups.settled(&self.client, followup);
            self.dispatch.note_started(started);
            self.record_command_result(result);
            self.projection.mark_dirty();
            self.collect_results();
        }
    }

    fn quit(&mut self, reply: QuitReply) {
        self.close(reply, None);
    }

    /// Answer a quit. One that arrives while a prompt is in flight waits for
    /// it; one whose wait saw a prompt start in a Session stops that Session.
    pub(super) fn close(&mut self, reply: QuitReply, started: Option<SessionWireId>) {
        // A startup attachment still waiting for the lane never starts
        // after a quit is taken; one refused for an import is kept.
        if self.dispatch.lane.submitting() || !self.work.imports.busy() {
            self.launch.cancel_wanted();
        }
        if self.dispatch.lane.submitting() {
            self.dispatch.defer_close(reply);
        } else if self.work.imports.busy() {
            let _ = reply.try_send(Err(crate::backend::QuitError::ImportRunning));
        } else if let Some(session) = started {
            // The prompt's own Session, wherever the selection is now.
            self.status = self.work.stops.dispatch(
                &mut self.client,
                Command::InterruptSession(session),
                Some(reply),
                &self.wake,
            );
        } else if let Some(session) = self.work.shells.session().cloned() {
            // A running !command is stopped, and its process group reaped,
            // before the interface leaves.
            self.status = self.work.stops.dispatch(
                &mut self.client,
                Command::InterruptSession(session),
                Some(reply),
                &self.wake,
            );
        } else if selected_running(&self.client)
            || self.work.stops.pending_for(self.client.selected())
        {
            // Close stops the execution without a per-execution fence.
            self.status = self.work.stops.dispatch(
                &mut self.client,
                Command::Interrupt(None),
                Some(reply),
                &self.wake,
            );
        } else {
            let _ = reply.try_send(Ok(()));
            let _ = self.ui_wake.try_send(());
        }
    }
}
