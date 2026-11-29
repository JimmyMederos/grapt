//! Command intake, dispatch and per-command status reporting.
use super::Driver;
use crate::backend::{
    activity::selected_running, closing, first_prompt, import, interrupt, setup, Command,
    CommandId, QuitReply,
};
use grapt_client::ClientError;

impl Driver<'_> {
    pub(super) fn read_commands(&mut self) {
        // Adjacent view requests have no effects between them: attach only the
        // newest one. Preserve ordering around submissions, replies and stops:
        // commands behind a reply or open wait for it, a Quit never does.
        // Commands never wait for the UI to take a view: a full chunk leaves
        // a backlog, and the next pass begins without sleeping.
        self.backlog = self.lane.fill(&self.commands, self.updates);
        let holders = closing::Holders {
            ledger: &mut self.ledger,
            selection: &mut self.selection,
            pages: &mut self.pages,
            roster: &mut self.roster,
            models: &mut self.models,
            status: &mut self.status,
        };
        let mut batch = self
            .lane
            .next(&self.commands, self.updates, (&self.client, holders));
        if !self.lane.quitting() && self.updates.refresh_requested() {
            batch.insert(0, self.updates.envelope(Command::RefreshModels));
        }
        for (id, command) in batch {
            self.handle_command(id, command);
        }
    }

    fn handle_command(&mut self, id: CommandId, command: Command) {
        // Each command's results leave their holders before the next
        // command runs, so none can replace another's.
        self.collect_results();
        self.publish = true;
        self.submissions.cancel_for(&command);
        self.pages.asked(id, &command);
        let literal_startup = matches!(&command, Command::StartupPrompt(_));
        let result = match command {
            Command::Followup(request) if self.stops.pending_for(Some(&request.session)) => {
                self.followups.result = Some((id, crate::followups::Custody::Refused));
                Err(interrupt::submission_refused())
            }
            Command::Followup(request) => {
                let ready = first_prompt::ready(&self.client, self.startup)
                    && !self.submissions.preparing();
                self.followups.submit(&mut self.client, request, ready, id)
            }
            Command::StartupRead => setup::retry(
                &mut self.client,
                &mut self.directory,
                &mut self.startup,
                self.config.session.as_ref(),
                self.config.directory.as_deref(),
            )
            .map(|()| {
                self.roster = setup::roster(&self.client);
            }),
            Command::SubmitImages(prompt) => {
                self.submit_images(id, prompt);
                return;
            }
            Command::Submit(text) | Command::StartupPrompt(text) => {
                self.submit_text(id, text, literal_startup);
                return;
            }
            Command::Retry(text) => self.retry_prompt(id, text),
            Command::Select(request) => {
                self.pages.clear();
                self.startup = crate::launch::Readiness::Manual;
                self.roster = None;
                self.lane.open(
                    (&mut self.client, &mut self.reads),
                    &mut self.directory,
                    id,
                    &request.id,
                );
                return;
            }
            command @ (Command::Interrupt(_)
            | Command::InterruptAndResume(_)
            | Command::InterruptSession(_)) => {
                self.status = self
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
                self.catalog_needs.models = true;
                Ok(())
            }
            Command::Commands => {
                self.client.open_commands();
                Ok(())
            }
            Command::Roster => {
                self.roster = Some(self.client.agents().to_vec());
                Ok(())
            }
            Command::Model(_) if !self.startup.attached() => {
                self.model_result = Some((id, false));
                Err(grapt_client::ClientError::SelectionIncomplete)
            }
            command @ (Command::Reply(..)
            | Command::Browse(_)
            | Command::ChooseAgent(_)
            | Command::Model(_)
            | Command::SessionSearch(_)
            | Command::ManageSession(_)
            | Command::Form(_)
            | Command::RevokeGrant(_)) => {
                self.lane
                    .start((&mut self.client, &mut self.reads), id, command);
                return;
            }
        };
        self.record_command_result(result);
    }

    fn refresh_models(&mut self) -> Result<(), ClientError> {
        self.catalog_needs.connections = true;
        if matches!(
            self.startup,
            crate::launch::Readiness::Unresolved | crate::launch::Readiness::Paused
        ) {
            setup::retry(
                &mut self.client,
                &mut self.directory,
                &mut self.startup,
                self.config.session.as_ref(),
                self.config.directory.as_deref(),
            )
        } else {
            self.client.refresh_connection_catalog()
        }
    }

    fn record_command_result(&mut self, result: Result<(), ClientError>) {
        self.status = match result {
            Ok(()) => "Connected".into(),
            Err(e) if self.startup == crate::launch::Readiness::Paused => {
                if self.client.peer_mut().read_health.transient(&e) {
                    self.startup_retry = Some(tokio::time::Instant::now() + setup::RETRY_DELAY);
                }
                setup::paused(&e, self.startup_retry.is_some())
            }
            Err(e) if self.client.peer_mut().read_health.transient(&e) => "Connected".into(),
            Err(e) => e.to_string(),
        };
    }

    fn submit_images(&mut self, id: CommandId, prompt: crate::images::Prompt) {
        if !self.startup.can_submit() || self.stops.pending_for(self.client.selected()) {
            self.submissions.image_result = Some((id, crate::images::Settlement::Rejected));
            self.submissions.outcome = Some((id, (prompt.text, false, true)));
            let error = self.submission_refusal();
            self.record_command_result(Err(error));
            return;
        }
        let dispatched = self.submissions.submit_image(&mut self.client, prompt, id);
        self.apply_dispatch(id, dispatched);
    }

    fn submit_text(&mut self, id: CommandId, text: String, literal_startup: bool) {
        if !self.startup.can_submit() || self.stops.pending_for(self.client.selected()) {
            self.submissions.outcome = Some((id, (text, false, !literal_startup)));
            let error = self.submission_refusal();
            self.record_command_result(Err(error));
            return;
        }
        if !literal_startup && import::matches(&text) {
            let ready = self.client.peer_mut().connection().state.streaming()
                && !selected_running(&self.client)
                && self.client.catalog_validated()
                && !self.client.operator_request_pending()
                && !self.submissions.preparing();
            let done = self.imports.start(
                &self.client,
                &self.config,
                text,
                self.wake.clone(),
                (ready, id),
            );
            self.status = done.notice.clone();
            self.submissions.command = Some((id, done));
            return;
        }
        let dispatched = self
            .submissions
            .submit(&mut self.client, text, literal_startup, id);
        self.apply_dispatch(id, dispatched);
    }

    fn submission_refusal(&self) -> ClientError {
        if self.stops.pending_for(self.client.selected()) {
            interrupt::submission_refused()
        } else {
            ClientError::SelectionIncomplete
        }
    }

    fn apply_dispatch(&mut self, id: CommandId, dispatched: first_prompt::Dispatch) {
        self.status = dispatched.notice;
        if let Some((movement, changed)) = dispatched.navigation {
            self.pages.moved(id, movement, changed);
        }
        if dispatched.models.is_some() {
            self.models = dispatched.models;
        }
    }

    fn retry_prompt(&mut self, id: CommandId, text: String) -> Result<(), ClientError> {
        if !self.startup.can_submit() {
            return Err(ClientError::SelectionIncomplete);
        }
        if self.stops.pending_for(self.client.selected()) {
            self.submissions.retry_result(self.client.selected(), false);
            return Err(interrupt::submission_refused());
        }
        let result = self.client.retry_prompt(&text);
        self.submissions
            .retry_result(self.client.selected(), result.is_ok());
        match result {
            Ok(clear_human_draft) => {
                self.submissions.outcome = Some((id, (text, clear_human_draft, clear_human_draft)));
                if clear_human_draft {
                    Ok(())
                } else {
                    Err(ClientError::EarlierSubmitted)
                }
            }
            Err(error) => {
                self.submissions.outcome = Some((id, (text, false, true)));
                Err(error)
            }
        }
    }

    fn quit(&mut self, reply: QuitReply) {
        if self.imports.busy() {
            let _ = reply.try_send(Err(
                "Import is still running; wait for its result before closing.".into(),
            ));
        } else if selected_running(&self.client) || self.stops.pending_for(self.client.selected()) {
            // Close stops the execution without a per-execution fence.
            self.status = self.stops.dispatch(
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
