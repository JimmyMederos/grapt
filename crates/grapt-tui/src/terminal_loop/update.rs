//! Applies ordered backend results and projects the current Session on screen.
use super::TerminalLoop;
use crate::{backend, ui::Ui};

impl TerminalLoop<'_> {
    pub(super) fn poll_update(&mut self) {
        if let Some(update) = self.backend.take_update() {
            let _ = self.wake.try_send(());
            match update {
                Ok(update) => self.install_update(update),
                Err(error) => {
                    self.ui.session.set(|part| &mut part.checkpoint_next, None);
                    self.ui.input.followups.disconnected();
                    self.ui.quit.backend_failed(error.unattached());
                    self.ui.status = error.to_string();
                    self.dirty = true;
                }
            }
        }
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
        self.access
            .with_output(|| self.notifier.update(&update, self.input_started.elapsed()));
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
            update.completion.take(),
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
        let directory = update.form_location.as_ref().map(|l| l.directory.as_str());
        let branch = update.git_branch.take();
        self.dirty |= self.ui.workspace.update(|w| w.locate(directory, branch));
        self.dirty |= self.ui.input.mentions.workspace(directory);
        self.dirty |= self
            .ui
            .stateengine_update(std::mem::take(&mut update.stateengine));
        self.dirty |= self
            .ui
            .input
            .slash
            .catalog(std::mem::take(&mut update.slash));
        if let Some(roster) = update.roster.take() {
            self.dirty |= self.ui.roster_update(roster);
        }
        if let Some(read) = update.usage_history.take() {
            crate::usage::read_settled(&mut self.ui, read);
            self.dirty = true;
        }
        self.dirty |= self
            .ui
            .session_update(update.selected.clone(), update.activity.running);
        // A seat view belongs to the local session it was opened over.
        let viewing = self.ui.workspace.seat_view.is_some();
        crate::subagents::seat_view::follow_session(&mut self.ui, self.backend);
        self.dirty |= viewing != self.ui.workspace.seat_view.is_some();
        self.ui.session.set(
            |part| &mut part.live_execution,
            update.activity.execution.clone(),
        );
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.queued, std::mem::take(&mut update.queued));
        let (changed, obsolete_history) = self.ui.transcript_update(
            (
                update.transcript.reset,
                update.start,
                std::mem::take(&mut update.rows),
                update.transcript.reconcile,
            ),
            &update.navigation,
        );
        self.dirty |= changed;
        if !obsolete_history {
            for (index, row) in std::mem::take(&mut update.patches) {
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
            update.form_location,
            update.forms,
            update.activity.running,
            update.streamed_tokens,
            tokio::time::Instant::now(),
        );
        // The other results apply in the order they settled, once
        // the view's session state is installed; then any safety
        // notice deferred from another session's view.
        self.dirty |= deliver(&mut self.ui, settled, true);
        self.dirty |= self.ui.publish_command_result(None);
        // A completion opens the pane or picker these then fill.
        self.dirty |= self.ui.mcp_update(update.mcp_summary, update.mcp_detail);
        self.dirty |= self.ui.model_update(update.model, update.models, None);
        self.ui.session.set(|part| &mut part.title, update.title);
        if !obsolete_history {
            self.ui.session.set(
                |part| &mut part.history.browsing,
                update.transcript.browsing,
            );
        }
        self.dirty |= self.ui.restore_failed_input();
        if !obsolete_history {
            self.ui.navigation.edges = update.history_edges;
        }
        self.dirty |= self
            .ui
            .settle_navigation(&update.navigation, &update.navigation_dropped);
    }

    fn install_status(&mut self, update: &mut backend::Update) {
        self.dirty |= self.ui.permission_update(update.permission.take());
        let permissions = &mut self.ui.permissions;
        self.dirty |= permissions.set(|p| &mut p.asks, std::mem::take(&mut update.asks));
        self.dirty |= permissions.set(|p| &mut p.policy, update.policy.take());
        self.dirty |= permissions.set(|p| &mut p.bypass_permissions, update.bypass_permissions);
        self.dirty |= self
            .ui
            .workspace
            .set(|part| &mut part.mail_attention, update.mail_attention);
        self.dirty |= self.ui.workspace.set(
            |part| &mut part.continuity_attention,
            update.continuity_attention,
        );
        self.dirty |= self.ui.session.set(
            |part| &mut part.history.stream_gap,
            update.connection.stream_gap,
        );
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.feedback, update.feedback.take());
        self.ui.session.set(
            |part| &mut part.failed_execution,
            update.failed_execution.take(),
        );
        self.dirty |= self
            .ui
            .usage
            .set(|part| &mut part.snapshot, std::mem::take(&mut update.usage));
        self.dirty |= self.ui.status != update.status
            || self.ui.workspace.repository_status != update.repository_status
            || self.ui.session.history.browsing != update.transcript.browsing
            || self.ui.session.agents != update.agents
            || self.ui.session.title != update.title
            || self.ui.session.model != update.model;
        self.ui
            .session
            .set(|part| &mut part.agents, std::mem::take(&mut update.agents));
        self.dirty |= self
            .ui
            .session
            .set(|part| &mut part.catalog, update.catalog);
        self.dirty |= self
            .ui
            .switcher
            .observe(&self.ui.session.agents, tokio::time::Instant::now());
        self.ui.status = std::mem::take(&mut update.status);
        self.ui.workspace.set(
            |part| &mut part.repository_status,
            update.repository_status.take(),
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
