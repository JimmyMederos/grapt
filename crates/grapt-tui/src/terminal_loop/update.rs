//! Applies ordered backend results and projects the current Session on screen.
use super::TerminalLoop;
use crate::{backend, ui::Ui};

impl TerminalLoop<'_> {
    pub(super) fn poll_update(&mut self) -> Result<(), super::LoopError> {
        if let Some(update) = self.backend.take_update() {
            let _ = self.wake.try_send(());
            match update {
                Ok(update) => self.install_update(update),
                // A final startup refusal leaves no worker to receive edits.
                // An ongoing console close already owns the exit path.
                Err(error) if error.unattached() && !self.ui.quit.closing() => {
                    return Err(super::LoopError::Startup(error));
                }
                Err(error) => {
                    self.ui.session.set(|part| &mut part.checkpoint_next, None);
                    self.ui.input.followups.disconnected();
                    self.ui.quit.backend_failed(error.unattached());
                    self.ui.status = error.to_string();
                    self.dirty = true;
                }
            }
        }
        Ok(())
    }

    fn install_update(&mut self, mut update: backend::Update) {
        // Follow-up custody and image settlement write only their own
        // drafts, which no other result reads, and land first as before.
        let (early, settled): (Vec<_>, Vec<_>) = std::mem::take(&mut update.outcomes)
            .into_iter()
            .partition(|settled| {
                matches!(
                    settled.outcome,
                    backend::Outcome::Followup(..) | backend::Outcome::Image(..)
                )
            });
        for settled in early {
            self.dirty |= match settled.outcome {
                backend::Outcome::Followup(custody) => {
                    self.ui.input.followups.acknowledge(settled.id, custody)
                }
                backend::Outcome::Image(accepted) => {
                    self.ui.input.images.settle(settled.id, accepted)
                }
                _ => false,
            };
        }
        self.notifier
            .set_enabled(self.ui.preferences.values.notifications);
        // A notice written while frames wait would land inside a queued frame.
        if !self.output_stalled() {
            self.access
                .with_output(|| self.notifier.update(&update, self.input_started.elapsed()));
        }
        for preview in std::mem::take(&mut update.previews) {
            self.ui.views.warm(preview);
        }
        let current = self.ui.accept_selection_update(update.selection, &mut []);
        if current {
            self.install_current_view(update, settled);
        } else {
            self.dirty |= deliver(&mut self.ui, settled, false);
        }
    }

    fn install_current_view(
        &mut self,
        mut update: backend::Update,
        settled: Vec<backend::Settled>,
    ) {
        self.ui.input.sending.observe(update.selected.clone());
        self.ui.input.followups.observe(
            update.selected.clone(),
            update.activity.completion.take(),
            update.connection.connected,
            update.activity.observed_running,
        );
        self.ui
            .session
            .set(|part| &mut part.link, update.connection.link);
        self.ui.launch.update(update.startup);
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.prompt_ready, update.prompt_ready);
        let branch = update.workspace.git_branch.take();
        let directory = update.workspace.directory();
        self.dirty |= self.ui.workspace.update(|w| w.locate(directory, branch));
        self.dirty |= self.ui.input.mentions.workspace(directory);
        self.dirty |= self
            .ui
            .stateengine_update(std::mem::take(&mut update.workspace.stateengine));
        self.dirty |= self
            .ui
            .input
            .slash
            .catalog(std::mem::take(&mut update.catalog.slash));
        if let Some(roster) = update.catalog.roster.take() {
            self.dirty |= self.ui.roster_update(roster);
        }
        if let Some(read) = update.usage.history.take() {
            self.ui.usage.edit().settle(read);
            self.dirty = true;
        }
        self.dirty |= self
            .ui
            .session_update(update.selected.clone(), update.activity.running);
        // A seat view belongs to the local session it was opened over.
        let viewing = self.ui.workspace.seat_view.is_some();
        crate::ui_ops::seat_view::follow_session(&mut self.ui, self.backend);
        self.dirty |= viewing != self.ui.workspace.seat_view.is_some();
        self.dirty |= self.ui.session.set(
            |part| &mut part.waits_for_command,
            update.activity.waits_for_command,
        );
        self.ui.session.set(
            |part| &mut part.live_execution,
            update.activity.execution.clone(),
        );
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.queued, std::mem::take(&mut update.queued));
        let (changed, obsolete_history) = self.ui.transcript_update(
            update.transcript.take_window(),
            &update.transcript.navigation,
        );
        self.dirty |= changed;
        if !obsolete_history {
            for (index, row) in std::mem::take(&mut update.transcript.patches) {
                self.dirty |= self.ui.transcript.update(false, index, vec![row]);
            }
        }
        self.dirty |= self.ui.transcript.observe_running(update.activity.running);
        self.dirty |= self
            .ui
            .transcript
            .observe_compacting(update.activity.compacting);
        self.install_status(&mut update);
        // Update form state before observing activity so clearing a
        // question form restores Thinking on the very first resumed update.
        self.dirty |= self.ui.apply_forms_and_activity(
            update.selected,
            update.workspace.form_location,
            update.workspace.forms,
            update.activity.running,
            update.activity.streamed_tokens,
            tokio::time::Instant::now(),
        );
        // The other results apply in the order they settled, once
        // the view's session state is installed; then any safety
        // notice deferred from another session's view.
        self.dirty |= deliver(&mut self.ui, settled, true);
        self.dirty |= self.ui.publish_command_result(None);
        // A completion opens the pane or picker these then fill.
        self.dirty |= self
            .ui
            .mcp_update(update.catalog.mcp_summary, update.catalog.mcp_detail);
        self.dirty |= self
            .ui
            .model_update(update.catalog.model, update.catalog.models, None);
        self.ui.session.set(|part| &mut part.title, update.title);
        if !obsolete_history {
            self.install_page(update.transcript.browsing, update.transcript.live_reply);
        }
        self.dirty |= self.ui.restore_failed_input();
        if !obsolete_history {
            self.ui.navigation.edges = update.transcript.history_edges;
        }
        self.dirty |= self.ui.settle_navigation(
            &update.transcript.navigation,
            &update.transcript.navigation_dropped,
        );
    }

    /// Whether an older page is shown, and the newest reply it leaves out.
    fn install_page(&mut self, browsing: bool, live_reply: Vec<grapt_client::SharedSlice>) {
        let session = &mut self.ui.session;
        session.set(|part| &mut part.history.browsing, browsing);
        session.set(|part| &mut part.history.live_reply, live_reply);
    }

    fn install_status(&mut self, update: &mut backend::Update) {
        self.dirty |= self.ui.permission_update(update.permissions.active.take());
        let permissions = &mut self.ui.permissions;
        self.dirty |= permissions.set(
            |p| &mut p.asks,
            std::mem::take(&mut update.permissions.asks),
        );
        self.dirty |= permissions.set(|p| &mut p.policy, update.permissions.policy.take());
        self.dirty |= permissions.set(|p| &mut p.bypass_permissions, update.permissions.bypass);
        self.dirty |= self.ui.workspace.set(
            |part| &mut part.mail_attention,
            update.workspace.mail_attention,
        );
        self.dirty |= self.ui.workspace.set(
            |part| &mut part.continuity_attention,
            update.workspace.continuity_attention,
        );
        self.dirty |= self.ui.session.set(
            |part| &mut part.history.stream_gap,
            update.connection.stream_gap,
        );
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.feedback, update.activity.feedback.take());
        self.ui.session.set(
            |part| &mut part.failed_execution,
            update.activity.failed_execution.take(),
        );
        self.dirty |= self.ui.usage.set(
            |part| &mut part.snapshot,
            std::mem::take(&mut update.usage.snapshot),
        );
        self.dirty |= self.ui.status != update.status
            || self.ui.workspace.repository_status != update.workspace.repository_status
            || self.ui.session.history.browsing != update.transcript.browsing
            || self.ui.session.agents != update.catalog.agents
            || self.ui.session.title != update.title
            || self.ui.session.model != update.catalog.model;
        self.ui.session.set(
            |part| &mut part.agents,
            std::mem::take(&mut update.catalog.agents),
        );
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.catalog, update.catalog.reach);
        self.dirty |= self
            .ui
            .switcher
            .observe(&self.ui.session.agents, tokio::time::Instant::now());
        self.ui.status = std::mem::take(&mut update.status);
        self.ui.workspace.set(
            |part| &mut part.repository_status,
            update.workspace.repository_status.take(),
        );
    }
}

/// Apply one view's results in the order they settled. For a session the UI
/// no longer shows, only what always applied there still does: submissions
/// settle, a safety notice is deferred, and session messages land.
pub(crate) fn deliver(ui: &mut Ui, settled: Vec<backend::Settled>, current: bool) -> bool {
    use backend::Outcome;
    let mut dirty = false;
    for backend::Settled { outcome, .. } in settled {
        dirty |= match outcome {
            Outcome::Submission(text, accepted, human) => {
                crate::ui_ops::sending::submission(ui, (text, accepted, human), current)
            }
            Outcome::Command(done) if current => ui.publish_command_result(Some(*done)),
            // A status-only notice, such as a refused request, is no view of
            // the Session it ran in: it reaches the footer wherever it ran.
            Outcome::Command(mut done) => {
                let warned = done
                    .take_status_notice()
                    .map(|notice| ui.notices.edit().service(notice))
                    .is_some();
                let settled = if done.sent {
                    ui.settle_sent_command(&done.text)
                } else {
                    elsewhere(ui, *done)
                };
                warned || settled
            }
            Outcome::Model(accepted) if current => {
                ui.model_update(ui.session.model.clone(), None, Some(accepted))
            }
            Outcome::Form(reply) if current => ui.forms.reply(reply),
            Outcome::Session(message) => {
                crate::ui_ops::sessions::session_message(ui, message);
                true
            }
            Outcome::Model(_) | Outcome::Form(_) | Outcome::Followup(..) | Outcome::Image(..) => {
                false
            }
        };
    }
    dirty
}

/// A command result for a Session the UI no longer shows keeps only its
/// safety details. An effect that cannot be undone keeps them too, and the
/// draft of a made Session or a confirmed change is consumed.
fn elsewhere(ui: &mut Ui, mut done: backend::commands::Completion) -> bool {
    use backend::commands::Effect;
    let mut changed = false;
    if done.keep_as_safety() && matches!(done.effect, Effect::Made(_) | Effect::Applied) {
        changed = ui.settle_sent_command(&done.text);
        done.consume = false;
    }
    ui.defer_safety(done) || changed
}
